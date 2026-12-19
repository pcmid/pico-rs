use std::collections::BTreeSet;
use std::os::fd::AsRawFd;
use std::os::unix::io::OwnedFd;
use std::time::{Duration, Instant};

use pico_ipc::render::{
    BeginFrameOk, EndFrameOk, RenderOkEnvelope, RenderRpcError, RenderWireResponse, WaitFrameOk,
    WaitSlotStatus, WaitSwapchainImageOk,
};
use pico_ipc::time::MonotonicNs;

use crate::daemon_core::DEFAULT_DISPLAY_PERIOD_NS;
use crate::openxr_ipc::{FrameConsumeMode, ok_resp};

use super::compute_predicted_display_time_ns;
use super::registry::{OpenXrRegistry, PendingSwapchainWait};

impl OpenXrRegistry {
    pub fn wait_frame(
        &mut self,
        session_id: u64,
        display_period_ns: i64,
    ) -> Result<WaitFrameOk, RenderRpcError> {
        let entry = self
            .active_sessions
            .get_mut(&session_id)
            .ok_or(RenderRpcError::InvalidSession { session_id })?;
        if entry.pending_waited_frames >= 1 {
            return Err(RenderRpcError::ProtocolViolation {
                detail:
                    "WaitFrame already pending without BeginFrame; duplicate WaitFrame rejected"
                        .to_owned(),
            });
        }
        entry.pending_waited_frames = 1;
        let effective_period = if display_period_ns > 0 {
            display_period_ns
        } else {
            DEFAULT_DISPLAY_PERIOD_NS
        };
        let now_ns = MonotonicNs::now().as_ns();
        let predicted_ns =
            compute_predicted_display_time_ns(now_ns, entry.last_predicted_display_time_ns);
        entry.last_predicted_display_time_ns = predicted_ns;
        Ok(WaitFrameOk {
            predicted_display_time: MonotonicNs::from_raw_ns(predicted_ns),
            predicted_display_period_ns: effective_period,
            should_render: true,
        })
    }

    pub fn begin_frame(&mut self, session_id: u64) -> Result<BeginFrameOk, RenderRpcError> {
        let entry = self
            .active_sessions
            .get_mut(&session_id)
            .ok_or(RenderRpcError::InvalidSession { session_id })?;
        if entry.pending_waited_frames == 0 {
            return Err(RenderRpcError::ProtocolViolation {
                detail: "WaitFrame not called before BeginFrame".to_owned(),
            });
        }
        entry.pending_waited_frames -= 1;
        let frame_discarded = entry.frame_begun;
        entry.frame_begun = true;
        Ok(BeginFrameOk { frame_discarded })
    }

    pub fn end_frame(
        &mut self,
        session_id: u64,
        swapchain_ids: &[u64],
        consume_mode: FrameConsumeMode,
    ) -> Result<EndFrameOk, RenderRpcError> {
        let entry = self
            .active_sessions
            .get_mut(&session_id)
            .ok_or(RenderRpcError::InvalidSession { session_id })?;
        if !entry.frame_begun {
            return Err(RenderRpcError::ProtocolViolation {
                detail: "BeginFrame not called before EndFrame".to_owned(),
            });
        }

        let mut unique_ids = BTreeSet::new();
        let mut ordered_ids = Vec::new();
        for &sc_id in swapchain_ids {
            if unique_ids.insert(sc_id) {
                let Some(sc) = self.swapchains.get(&sc_id) else {
                    return Err(RenderRpcError::InvalidSwapchain {
                        swapchain_id: sc_id,
                    });
                };
                if sc.owner_session_id != session_id {
                    return Err(RenderRpcError::InvalidSwapchain {
                        swapchain_id: sc_id,
                    });
                }
                if !sc.tracker.has_released_ready() {
                    return Err(RenderRpcError::InvalidSlotTransition {
                        detail: "no ReleasedReady image slot available for EndFrame".to_owned(),
                    });
                }
                ordered_ids.push(sc_id);
            }
        }

        let mut in_flight_slots = Vec::with_capacity(ordered_ids.len());
        for sc_id in &ordered_ids {
            let tracker = self.swapchain_mut(session_id, *sc_id)?;
            let slot_idx = tracker.lock_for_end_frame()?;
            in_flight_slots.push((*sc_id, slot_idx));
        }

        if let Some(entry) = self.active_sessions.get_mut(&session_id) {
            entry.frame_begun = false;
        }

        if consume_mode == FrameConsumeMode::Immediate {
            for &(sc_id, slot_idx) in &in_flight_slots {
                let _ = self.complete_consume(session_id, sc_id, slot_idx);
            }
        }

        Ok(EndFrameOk { in_flight_slots })
    }

    pub fn wait_swapchain_image_or_park(
        &mut self,
        session_id: u64,
        swapchain_id: u64,
        timeout_ns: i64,
        reply: tokio::sync::oneshot::Sender<(RenderWireResponse, Vec<OwnedFd>)>,
    ) {
        self.wait_swapchain_image_or_park_with_client(
            None,
            session_id,
            swapchain_id,
            timeout_ns,
            reply,
        );
    }

    pub(in crate::daemon_core) fn wait_swapchain_image_or_park_with_client(
        &mut self,
        waiter_raw_client_id: Option<u64>,
        session_id: u64,
        swapchain_id: u64,
        timeout_ns: i64,
        reply: tokio::sync::oneshot::Sender<(RenderWireResponse, Vec<OwnedFd>)>,
    ) {
        if !self.active_sessions.contains_key(&session_id) {
            let _ = reply.send((
                Err(RenderRpcError::InvalidSession { session_id }),
                Vec::new(),
            ));
            return;
        }
        let Some(entry) = self.swapchains.get_mut(&swapchain_id) else {
            let _ = reply.send((
                Err(RenderRpcError::InvalidSwapchain { swapchain_id }),
                Vec::new(),
            ));
            return;
        };
        if entry.owner_session_id != session_id {
            let _ = reply.send((
                Err(RenderRpcError::InvalidSwapchain { swapchain_id }),
                Vec::new(),
            ));
            return;
        }
        if entry
            .pending_wait
            .as_ref()
            .is_some_and(|pw| !pw.reply.is_closed())
        {
            let _ = reply.send((
                Err(RenderRpcError::InvalidSlotTransition {
                    detail: "a WaitSwapchainImage request is already pending on this swapchain"
                        .to_owned(),
                }),
                Vec::new(),
            ));
            return;
        }
        entry.pending_wait = None;
        match entry.tracker.try_wait_acquired() {
            Ok(WaitSlotStatus::Ready(slot_index)) => {
                let _ = reply.send((
                    ok_resp(RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                        slot_index,
                        timed_out: false,
                    })),
                    Vec::new(),
                ));
            }
            Ok(WaitSlotStatus::PendingConsumer(slot_index)) => {
                if timeout_ns <= 0 {
                    let _ = reply.send((
                        ok_resp(RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                            slot_index,
                            timed_out: true,
                        })),
                        Vec::new(),
                    ));
                } else {
                    let deadline = if timeout_ns == i64::MAX {
                        None
                    } else {
                        Instant::now().checked_add(Duration::from_nanos(timeout_ns as u64))
                    };
                    entry.pending_wait = Some(PendingSwapchainWait {
                        slot_index,
                        deadline,
                        waiter_raw_client_id,
                        reply,
                    });
                }
            }
            Err(err) => {
                let _ = reply.send((Err(err), Vec::new()));
            }
        }
    }

    pub fn next_wait_deadline(&self) -> Option<Instant> {
        self.swapchains
            .values()
            .filter_map(|e| e.pending_wait.as_ref().and_then(|pw| pw.deadline))
            .min()
    }

    pub fn expire_pending_waits(&mut self, now: Instant) -> usize {
        let mut expired = 0usize;
        for entry in self.swapchains.values_mut() {
            if entry
                .pending_wait
                .as_ref()
                .and_then(|pw| pw.deadline)
                .is_some_and(|d| now >= d)
                && let Some(pw) = entry.pending_wait.take()
            {
                let _ = pw.reply.send((
                    ok_resp(RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                        slot_index: pw.slot_index,
                        timed_out: true,
                    })),
                    Vec::new(),
                ));
                expired += 1;
            }
        }
        expired
    }

    pub fn complete_consume(
        &mut self,
        session_id: u64,
        swapchain_id: u64,
        slot_index: u32,
    ) -> Result<(), RenderRpcError> {
        if !self.active_sessions.contains_key(&session_id) {
            return Err(RenderRpcError::InvalidSession { session_id });
        }
        let entry = self
            .swapchains
            .get_mut(&swapchain_id)
            .ok_or(RenderRpcError::InvalidSwapchain { swapchain_id })?;
        if entry.owner_session_id != session_id {
            return Err(RenderRpcError::InvalidSwapchain { swapchain_id });
        }
        entry.tracker.complete_consume(slot_index)?;
        if entry
            .pending_wait
            .as_ref()
            .is_some_and(|pw| pw.slot_index == slot_index)
            && let Some(pw) = entry.pending_wait.take()
        {
            let resp = match entry.tracker.try_wait_acquired() {
                Ok(WaitSlotStatus::Ready(ready_idx)) => (
                    ok_resp(RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                        slot_index: ready_idx,
                        timed_out: false,
                    })),
                    Vec::new(),
                ),
                Ok(WaitSlotStatus::PendingConsumer(pending_idx)) => (
                    ok_resp(RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                        slot_index: pending_idx,
                        timed_out: true,
                    })),
                    Vec::new(),
                ),
                Err(err) => (Err(err), Vec::new()),
            };
            let _ = pw.reply.send(resp);
        }
        Ok(())
    }

    /// 进程退出时释放所有 OpenXR 会话、Swapchain 及持有的服务端 FD。
    pub fn clear_all(&mut self) {
        for (_, mut entry) in std::mem::take(&mut self.swapchains) {
            if let Some(pw) = entry.pending_wait.take() {
                let _ = pw.reply.send((
                    Err(RenderRpcError::InvalidSession {
                        session_id: entry.owner_session_id,
                    }),
                    Vec::new(),
                ));
            }
        }
        self.active_sessions.clear();
        self.raw_to_logical_client.clear();
        self.logical_client_sockets.clear();
        self.token_to_logical_client.clear();
        self.logical_client_token.clear();
    }
}

pub(super) fn wait_rejected_sync_fd_readable(sync_fd: &OwnedFd, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let rem_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: sync_fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` 指向栈上有效 `pollfd`，`sync_fd` 在调用期间有效。
        let rc = unsafe { libc::poll(&raw mut pfd, 1, rem_ms) };
        if rc > 0 {
            return;
        }
        if rc < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return;
    }
}
