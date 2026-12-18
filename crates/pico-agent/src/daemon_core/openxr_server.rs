use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::AsRawFd;
use std::os::unix::io::OwnedFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pico_ipc::control::ActiveStreamingMode;
use pico_ipc::render::{
    AcquireSwapchainImageOk, BeginFrameOk, CreateSessionOk, CreateSwapchainOk, DestroySessionOk,
    DestroySwapchainOk, EndFrameOk, EndSessionOk, ReleaseSwapchainImageOk, RenderHandshakeOk,
    RenderOkEnvelope, RenderRequestEnvelope, RenderRpcError, RenderWireResponse, SwapchainBacking,
    SwapchainSlotTracker, WaitFrameOk, WaitSlotStatus, WaitSwapchainImageOk,
};
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::negotiate_version;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{SteamVrState, UpdateSteamVrStateEvent};
use rand::RngCore;

use super::{DEFAULT_DISPLAY_PERIOD_NS, DaemonCore};
use crate::gpu_vulkan::{VulkanGpuContext, VulkanSwapchainImages};
use crate::openxr_ipc::{
    FrameConsumeMode, RenderServerEvent, SubmittedOpenXrFrame, SwapchainAllocMode,
    allocate_swapchain_backing, dup_fds_cloexec, ok_resp,
};
use crate::wireless_stream::CompletedOpenXrConsume;

/// OpenXR 客户端连接仍存活时的 `DestroySession (1 -> 0)` 重建宽限期：
/// 覆盖 `xrizer` / Proton OpenVR->OpenXR 桥接层在初始化阶段快速销毁并重建 `XrSession`（实测 35~90 ms），
/// 防止瞬时 `1 -> 0 -> 1` 误触发拆轨 `Transition` 把正在推流的 VR 会话杀回桌面。
const OPENXR_SESSION_RECREATE_GRACE: Duration = Duration::from_millis(800);

/// 对齐官方 `picostreaming-openxr.dll`（`frame.cpp:244`）：`xrWaitFrame` 直接输出当前单调时间 `now_ns`，
/// 仅在同纳秒连续调用时做 `+1ns` 严格单调递增保底，不做 VSync 栅格吸附、迟滞或 `+2*period` 推前。
pub(crate) fn compute_predicted_display_time_ns(
    now_ns: i64,
    last_predicted_display_time_ns: i64,
) -> i64 {
    if now_ns <= last_predicted_display_time_ns {
        last_predicted_display_time_ns.saturating_add(1)
    } else {
        now_ns
    }
}

#[derive(Debug)]
struct SessionEntry {
    owner_client_id: Option<u64>,
    vulkan_device_uuid: [u8; 16],
    pending_waited_frames: u8,
    frame_begun: bool,
    last_predicted_display_time_ns: i64,
}

#[derive(Debug)]
struct PendingSwapchainWait {
    slot_index: u32,
    deadline: Option<Instant>,
    waiter_raw_client_id: Option<u64>,
    reply: tokio::sync::oneshot::Sender<(RenderWireResponse, Vec<OwnedFd>)>,
}

#[derive(Debug)]
struct OwnedSwapchainEntry {
    owner_session_id: u64,
    tracker: SwapchainSlotTracker,
    server_fds: Vec<OwnedFd>,
    vulkan_images: Option<Arc<VulkanSwapchainImages>>,
    pending_wait: Option<PendingSwapchainWait>,
}

#[derive(Debug, Default)]
pub struct OpenXrRegistry {
    active_sessions: BTreeMap<u64, SessionEntry>,
    swapchains: BTreeMap<u64, OwnedSwapchainEntry>,
    raw_to_logical_client: BTreeMap<u64, u64>,
    logical_client_sockets: BTreeMap<u64, BTreeSet<u64>>,
    token_to_logical_client: BTreeMap<[u8; 16], u64>,
    logical_client_token: BTreeMap<u64, [u8; 16]>,
    next_id: u64,
}

impl OpenXrRegistry {
    pub fn active_session_count(&self) -> u32 {
        self.active_sessions.len() as u32
    }

    pub fn has_connected_clients(&self) -> bool {
        !self.raw_to_logical_client.is_empty()
    }

    pub fn swapchain_count(&self) -> usize {
        self.swapchains.len()
    }

    pub fn total_held_server_fds(&self) -> usize {
        self.swapchains
            .values()
            .map(|e| e.server_fds.len() + e.vulkan_images.as_ref().map_or(0, |vk| vk.slots().len()))
            .sum()
    }

    pub fn session_device_uuid(&self, session_id: u64) -> Option<[u8; 16]> {
        self.active_sessions
            .get(&session_id)
            .map(|s| s.vulkan_device_uuid)
    }

    pub fn swapchain_vulkan_images(
        &self,
        session_id: u64,
        swapchain_id: u64,
    ) -> Option<Arc<VulkanSwapchainImages>> {
        let entry = self.swapchains.get(&swapchain_id)?;
        if entry.owner_session_id != session_id {
            return None;
        }
        entry.vulkan_images.clone()
    }

    /// 登记主连接或将客户端同实例 `RenderIpcPool` 的并发连接通过 `attach_client_token` 绑定到同一逻辑 `client_id`。
    /// 返回 `(logical_client_id, client_token, is_primary_socket)`。
    pub fn register_or_attach_client_socket(
        &mut self,
        raw_client_id: u64,
        attach_token: Option<[u8; 16]>,
    ) -> Result<(u64, [u8; 16], bool), RenderRpcError> {
        if self.raw_to_logical_client.contains_key(&raw_client_id) {
            return Err(RenderRpcError::ProtocolViolation {
                detail: format!(
                    "duplicate RenderHandshakeRequest on already-registered socket {raw_client_id}"
                ),
            });
        }
        if let Some(token) = attach_token {
            let Some(&logical_id) = self.token_to_logical_client.get(&token) else {
                return Err(RenderRpcError::ProtocolViolation {
                    detail: "unknown or expired RenderHandshake attach_client_token".to_owned(),
                });
            };
            self.raw_to_logical_client.insert(raw_client_id, logical_id);
            self.logical_client_sockets
                .entry(logical_id)
                .or_default()
                .insert(raw_client_id);
            return Ok((logical_id, token, false));
        }

        let mut token = [0u8; 16];
        loop {
            rand::rng().fill_bytes(&mut token);
            if token != [0u8; 16] && !self.token_to_logical_client.contains_key(&token) {
                break;
            }
        }
        let logical_id = raw_client_id;
        self.raw_to_logical_client.insert(raw_client_id, logical_id);
        self.logical_client_sockets
            .entry(logical_id)
            .or_default()
            .insert(raw_client_id);
        self.token_to_logical_client.insert(token, logical_id);
        self.logical_client_token.insert(logical_id, token);
        Ok((logical_id, token, true))
    }

    pub fn resolve_logical_client_id(&self, raw_client_id: u64) -> u64 {
        self.raw_to_logical_client
            .get(&raw_client_id)
            .copied()
            .unwrap_or(raw_client_id)
    }

    pub fn register_session(&mut self, vulkan_device_uuid: [u8; 16]) -> u64 {
        self.register_client_session(None, vulkan_device_uuid)
    }

    pub fn register_client_session(
        &mut self,
        owner_client_id: Option<u64>,
        vulkan_device_uuid: [u8; 16],
    ) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.active_sessions.insert(
            id,
            SessionEntry {
                owner_client_id,
                vulkan_device_uuid,
                pending_waited_frames: 0,
                frame_begun: false,
                last_predicted_display_time_ns: 0,
            },
        );
        id
    }

    /// 同步 `xrEndSession`：重置会话双端帧状态与非在途 Swapchain 槽位，并立即唤醒挂起的 `WaitSwapchainImage`。
    pub fn end_session(&mut self, session_id: u64) -> Result<EndSessionOk, RenderRpcError> {
        let entry = self
            .active_sessions
            .get_mut(&session_id)
            .ok_or(RenderRpcError::InvalidSession { session_id })?;
        entry.pending_waited_frames = 0;
        entry.frame_begun = false;
        entry.last_predicted_display_time_ns = 0;

        for sc in self.swapchains.values_mut() {
            if sc.owner_session_id == session_id {
                if let Some(pw) = sc.pending_wait.take() {
                    let _ = pw.reply.send((
                        Err(RenderRpcError::ProtocolViolation {
                            detail: "OpenXR session ended while waiting on swapchain image"
                                .to_owned(),
                        }),
                        Vec::new(),
                    ));
                }
                sc.tracker.reset_for_end_session();
            }
        }
        Ok(EndSessionOk)
    }

    /// 销毁指定 OpenXR 会话，并级联清理该 `session_id` 名下的全部 Swapchain 及关联 FD。
    pub fn remove_session(&mut self, session_id: u64) -> bool {
        let existed = self.active_sessions.remove(&session_id).is_some();
        if existed {
            self.swapchains.retain(|_, entry| {
                if entry.owner_session_id == session_id {
                    if let Some(pw) = entry.pending_wait.take() {
                        let _ = pw.reply.send((
                            Err(RenderRpcError::InvalidSession { session_id }),
                            Vec::new(),
                        ));
                    }
                    false
                } else {
                    true
                }
            });
        }
        existed
    }

    /// 单条 `openxr.sock` 套接字断开：清理挂在该套接字上的 `pending_wait`；
    /// 仅当该逻辑客户端实例的所有池化连接全部关闭时，才级联销毁其名下的 OpenXR 会话与 Swapchain。
    pub fn on_client_socket_disconnected(&mut self, raw_client_id: u64) -> usize {
        for sc in self.swapchains.values_mut() {
            if sc
                .pending_wait
                .as_ref()
                .is_some_and(|pw| pw.waiter_raw_client_id == Some(raw_client_id))
            {
                sc.pending_wait = None;
            }
        }

        let logical_id = self
            .raw_to_logical_client
            .remove(&raw_client_id)
            .unwrap_or(raw_client_id);
        let all_sockets_closed = match self.logical_client_sockets.get_mut(&logical_id) {
            Some(sockets) => {
                sockets.remove(&raw_client_id);
                if sockets.is_empty() {
                    self.logical_client_sockets.remove(&logical_id);
                    true
                } else {
                    false
                }
            }
            None => true,
        };

        if all_sockets_closed {
            if let Some(tok) = self.logical_client_token.remove(&logical_id) {
                self.token_to_logical_client.remove(&tok);
            }
            self.remove_sessions_for_client(logical_id)
        } else {
            0
        }
    }

    /// 客户端断连时清理其名下所有 OpenXR 会话、Swapchain 及服务端 FD，保证零泄漏。
    pub fn remove_sessions_for_client(&mut self, client_id: u64) -> usize {
        let owned_ids: Vec<u64> = self
            .active_sessions
            .iter()
            .filter_map(|(&sid, entry)| {
                if entry.owner_client_id == Some(client_id) {
                    Some(sid)
                } else {
                    None
                }
            })
            .collect();
        for sid in &owned_ids {
            self.remove_session(*sid);
        }
        owned_ids.len()
    }

    pub fn verify_session_owner(
        &self,
        client_id: Option<u64>,
        session_id: u64,
    ) -> Result<(), RenderRpcError> {
        let Some(entry) = self.active_sessions.get(&session_id) else {
            return Err(RenderRpcError::InvalidSession { session_id });
        };
        if let Some(cid) = client_id {
            let logical_cid = self.resolve_logical_client_id(cid);
            if entry.owner_client_id != Some(logical_cid) {
                return Err(RenderRpcError::InvalidSession { session_id });
            }
        }
        Ok(())
    }

    pub fn create_swapchain(
        &mut self,
        session_id: u64,
        backing: &SwapchainBacking,
    ) -> Result<u64, RenderRpcError> {
        self.create_swapchain_with_fds(session_id, backing, Vec::new())
    }

    pub fn create_swapchain_with_fds(
        &mut self,
        session_id: u64,
        backing: &SwapchainBacking,
        server_fds: Vec<OwnedFd>,
    ) -> Result<u64, RenderRpcError> {
        self.create_swapchain_full(session_id, backing, server_fds, None)
    }

    pub fn create_swapchain_with_vulkan(
        &mut self,
        session_id: u64,
        backing: &SwapchainBacking,
        vulkan_images: Arc<VulkanSwapchainImages>,
    ) -> Result<u64, RenderRpcError> {
        self.create_swapchain_full(session_id, backing, Vec::new(), Some(vulkan_images))
    }

    fn create_swapchain_full(
        &mut self,
        session_id: u64,
        backing: &SwapchainBacking,
        server_fds: Vec<OwnedFd>,
        vulkan_images: Option<Arc<VulkanSwapchainImages>>,
    ) -> Result<u64, RenderRpcError> {
        if !self.active_sessions.contains_key(&session_id) {
            return Err(RenderRpcError::InvalidSession { session_id });
        }
        let tracker = SwapchainSlotTracker::from_backing(backing)?;
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.swapchains.insert(
            id,
            OwnedSwapchainEntry {
                owner_session_id: session_id,
                tracker,
                server_fds,
                vulkan_images,
                pending_wait: None,
            },
        );
        Ok(id)
    }

    pub fn swapchain_mut(
        &mut self,
        session_id: u64,
        swapchain_id: u64,
    ) -> Result<&mut SwapchainSlotTracker, RenderRpcError> {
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
        Ok(&mut entry.tracker)
    }

    pub fn destroy_swapchain(
        &mut self,
        session_id: u64,
        swapchain_id: u64,
    ) -> Result<(), RenderRpcError> {
        if !self.active_sessions.contains_key(&session_id) {
            return Err(RenderRpcError::InvalidSession { session_id });
        }
        let Some(entry) = self.swapchains.get(&swapchain_id) else {
            return Err(RenderRpcError::InvalidSwapchain { swapchain_id });
        };
        if entry.owner_session_id != session_id {
            return Err(RenderRpcError::InvalidSwapchain { swapchain_id });
        }
        if let Some(mut removed) = self.swapchains.remove(&swapchain_id)
            && let Some(pw) = removed.pending_wait.take()
        {
            let _ = pw.reply.send((
                Err(RenderRpcError::InvalidSwapchain { swapchain_id }),
                Vec::new(),
            ));
        }
        Ok(())
    }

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

    pub(super) fn wait_swapchain_image_or_park_with_client(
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

fn wait_rejected_sync_fd_readable(sync_fd: &OwnedFd, timeout: Duration) {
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

impl DaemonCore {
    pub fn next_openxr_session_exit_deadline(&self) -> Option<Instant> {
        self.pending_openxr_session_exit_deadline
    }

    pub fn expire_pending_openxr_session_exit(&mut self, now: Instant) {
        if let Some(deadline) = self.pending_openxr_session_exit_deadline
            && now >= deadline
        {
            self.pending_openxr_session_exit_deadline = None;
            if self.openxr_registry.active_session_count() == 0 {
                tracing::info!(
                    "OpenXR session recreate grace period expired with 0 active sessions; tearing down VR session"
                );
                self.on_last_openxr_session_exited();
                self.publish_state_snapshot();
            }
        }
    }

    pub(super) fn on_first_openxr_session_created(&mut self) {
        if !self.is_vr_game_env_ready() {
            return;
        }
        let should_notify = match self.authorized_session_mut() {
            Some(session)
                if !session.km_reverse_control_only
                    && session.wireless.steamvr_state == SteamVrState::Standby =>
            {
                session.wireless.steamvr_state = SteamVrState::Ready;
                true
            }
            _ => false,
        };
        if should_notify {
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(
                UpdateSteamVrStateEvent {
                    steamvr_state: SteamVrState::Ready.as_i32(),
                },
            )));
        }
    }

    pub(super) fn on_last_openxr_session_exited(&mut self) {
        let Some(mode_and_state) = self
            .authorized_session()
            .map(|s| (s.wireless.active_mode, s.wireless.steamvr_state))
        else {
            return;
        };
        if mode_and_state.0 == ActiveStreamingMode::VrStereo {
            let _ = self.exit_vr_streaming_to_desktop();
        } else if mode_and_state.1 == SteamVrState::Ready {
            if let Some(session) = self.authorized_session_mut() {
                session.wireless.steamvr_state = SteamVrState::Standby;
            }
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(
                UpdateSteamVrStateEvent {
                    steamvr_state: SteamVrState::Standby.as_i32(),
                },
            )));
        }
    }

    pub fn handle_render_event(&mut self, event: RenderServerEvent) {
        match event {
            RenderServerEvent::ClientDisconnected { client_id } => {
                let prev_count = self.openxr_registry.active_session_count();
                let removed = self
                    .openxr_registry
                    .on_client_socket_disconnected(client_id);
                let had_pending_grace = if !self.openxr_registry.has_connected_clients() {
                    self.pending_openxr_session_exit_deadline.take().is_some()
                } else {
                    false
                };
                if removed > 0 || had_pending_grace {
                    if self.openxr_registry.active_session_count() == 0
                        && (prev_count > 0 || had_pending_grace)
                    {
                        self.pending_openxr_session_exit_deadline = None;
                        self.on_last_openxr_session_exited();
                    }
                    self.publish_state_snapshot();
                }
            }
            RenderServerEvent::Request {
                client_id,
                request: RenderRequestEnvelope::WaitSwapchainImage(req),
                received_fds,
                reply,
            } => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    let _ = reply.send((Err(err), Vec::new()));
                    return;
                }
                self.openxr_registry
                    .wait_swapchain_image_or_park_with_client(
                        Some(client_id),
                        req.session_id,
                        req.swapchain_id,
                        req.timeout_ns,
                        reply,
                    );
            }
            RenderServerEvent::Request {
                client_id,
                request,
                received_fds,
                reply,
            } => {
                let response = self.process_render_request(client_id, request, received_fds);
                let _ = reply.send(response);
            }
        }
    }

    fn reclaim_rejected_vr_frame(&mut self, rejected: SubmittedOpenXrFrame) {
        self.vr_worker_rejected_frames = self.vr_worker_rejected_frames.saturating_add(1);
        tracing::warn!(
            session_id = rejected.session_id,
            display_time_ns = rejected.display_time.as_ns(),
            rejected_total = self.vr_worker_rejected_frames,
            "VR stereo worker frame queue full; dropping frame explicitly without falling back to default drainer"
        );
        let SubmittedOpenXrFrame {
            session_id,
            in_flight_slots,
            sync_fd,
            ..
        } = rejected;
        if let Some(fd) = sync_fd {
            if let (Some(complete_tx), Ok(rt)) = (
                self.vr_complete_tx.clone(),
                tokio::runtime::Handle::try_current(),
            ) {
                rt.spawn_blocking(move || {
                    wait_rejected_sync_fd_readable(&fd, Duration::from_secs(2));
                    drop(fd);
                    let _ = complete_tx.blocking_send(CompletedOpenXrConsume {
                        session_id,
                        in_flight_slots,
                    });
                });
                return;
            }
            wait_rejected_sync_fd_readable(&fd, Duration::from_secs(2));
            drop(fd);
        }
        for (sc_id, slot_idx) in in_flight_slots {
            let _ = self
                .openxr_registry
                .complete_consume(session_id, sc_id, slot_idx);
        }
    }

    pub(super) fn process_render_request(
        &mut self,
        client_id: u64,
        request: RenderRequestEnvelope,
        received_fds: Vec<OwnedFd>,
    ) -> (RenderWireResponse, Vec<OwnedFd>) {
        match request {
            RenderRequestEnvelope::Handshake(req) => {
                drop(received_fds);
                let negotiated = match negotiate_version(req.client_version) {
                    Ok(v) => v,
                    Err(err) => {
                        return (
                            Err(RenderRpcError::VersionMismatch {
                                detail: err.to_string(),
                            }),
                            Vec::new(),
                        );
                    }
                };
                let (_, client_token, is_primary) = match self
                    .openxr_registry
                    .register_or_attach_client_socket(client_id, req.attach_client_token)
                {
                    Ok(res) => res,
                    Err(err) => return (Err(err), Vec::new()),
                };
                let rec_w = self.vr_encode_config.src_eye_width;
                let rec_h = self.vr_encode_config.src_eye_height;
                if !is_primary {
                    return (
                        ok_resp(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                            negotiated_version: negotiated,
                            runtime_name: "pico-rs".to_owned(),
                            client_token: Some(client_token),
                            recommended_eye_width: rec_w,
                            recommended_eye_height: rec_h,
                        })),
                        Vec::new(),
                    );
                }
                match self.shm_writer.export_readonly_fd() {
                    Ok(ro_fd) => (
                        ok_resp(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                            negotiated_version: negotiated,
                            runtime_name: "pico-rs".to_owned(),
                            client_token: Some(client_token),
                            recommended_eye_width: rec_w,
                            recommended_eye_height: rec_h,
                        })),
                        vec![ro_fd],
                    ),
                    Err(err) => {
                        let _ = self
                            .openxr_registry
                            .on_client_socket_disconnected(client_id);
                        (
                            Err(RenderRpcError::Internal {
                                detail: format!(
                                    "failed to export read-only PICOTRK2 SHM FD: {err}"
                                ),
                            }),
                            Vec::new(),
                        )
                    }
                }
            }
            RenderRequestEnvelope::CreateSession(req) => {
                drop(received_fds);
                let had_pending_grace = self.pending_openxr_session_exit_deadline.take().is_some();
                let prev_count = self.openxr_registry.active_session_count();
                let logical_cid = self.openxr_registry.resolve_logical_client_id(client_id);
                let session_id = self
                    .openxr_registry
                    .register_client_session(Some(logical_cid), req.vulkan_device_uuid);
                if had_pending_grace {
                    tracing::info!(
                        session_id,
                        client_id = logical_cid,
                        "OpenXR session recreated within grace period; seamlessly continuing active VR stream"
                    );
                }
                if prev_count == 0 && self.openxr_registry.active_session_count() == 1 {
                    self.on_first_openxr_session_created();
                }
                self.publish_state_snapshot();
                (
                    ok_resp(RenderOkEnvelope::CreateSession(CreateSessionOk {
                        session_id,
                    })),
                    Vec::new(),
                )
            }
            RenderRequestEnvelope::EndSession(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self.openxr_registry.end_session(req.session_id) {
                    Ok(ok) => (ok_resp(RenderOkEnvelope::EndSession(ok)), Vec::new()),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::DestroySession(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                let prev_count = self.openxr_registry.active_session_count();
                self.openxr_registry.remove_session(req.session_id);
                if prev_count > 0 && self.openxr_registry.active_session_count() == 0 {
                    let hold_for_vr_recreate = self.authorized_session().is_some_and(|s| {
                        s.wireless.active_mode == ActiveStreamingMode::VrStereo
                            || s.wireless.steamvr_state == SteamVrState::Ready
                    });
                    if hold_for_vr_recreate && self.openxr_registry.has_connected_clients() {
                        tracing::info!(
                            destroyed_session_id = req.session_id,
                            grace_ms = OPENXR_SESSION_RECREATE_GRACE.as_millis() as u64,
                            "last OpenXR session destroyed while client socket remains connected; holding VR ready/streaming state for fast recreate"
                        );
                        self.pending_openxr_session_exit_deadline =
                            Some(Instant::now() + OPENXR_SESSION_RECREATE_GRACE);
                    } else {
                        self.pending_openxr_session_exit_deadline = None;
                        self.on_last_openxr_session_exited();
                    }
                }
                self.publish_state_snapshot();
                (
                    ok_resp(RenderOkEnvelope::DestroySession(DestroySessionOk)),
                    Vec::new(),
                )
            }
            RenderRequestEnvelope::CreateSwapchain(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                if req.sample_count == 0 {
                    return (
                        Err(RenderRpcError::ProtocolViolation {
                            detail: "Swapchain sample_count cannot be 0".to_owned(),
                        }),
                        Vec::new(),
                    );
                }
                let session_uuid = self
                    .openxr_registry
                    .session_device_uuid(req.session_id)
                    .unwrap_or([0u8; 16]);
                if let SwapchainAllocMode::VulkanOrHeadless { slot_count } =
                    self.swapchain_alloc_mode
                    && session_uuid != [0u8; 16]
                {
                    let ctx = match self.vulkan_contexts.get(&session_uuid) {
                        Some(existing) => Arc::clone(existing),
                        None => match VulkanGpuContext::for_device_uuid(session_uuid) {
                            Ok(created) => {
                                self.vulkan_contexts
                                    .insert(session_uuid, Arc::clone(&created));
                                created
                            }
                            Err(err) => return (Err(err.into()), Vec::new()),
                        },
                    };
                    let vk_sc = match ctx.allocate_swapchain(
                        req.width,
                        req.height,
                        req.format,
                        req.array_size,
                        req.sample_count,
                        req.usage_flags,
                        slot_count,
                    ) {
                        Ok(sc) => Arc::new(sc),
                        Err(err) => return (Err(err.into()), Vec::new()),
                    };
                    let client_fds = match vk_sc.dup_client_fds() {
                        Ok(fds) => fds,
                        Err(err) => {
                            return (
                                Err(RenderRpcError::Internal {
                                    detail: format!(
                                        "failed to duplicate Vulkan swapchain FD: {err}"
                                    ),
                                }),
                                Vec::new(),
                            );
                        }
                    };
                    let backing = vk_sc.to_wire_backing();
                    return match self.openxr_registry.create_swapchain_with_vulkan(
                        req.session_id,
                        &backing,
                        vk_sc,
                    ) {
                        Ok(swapchain_id) => (
                            ok_resp(RenderOkEnvelope::CreateSwapchain(CreateSwapchainOk {
                                swapchain_id,
                                backing,
                            })),
                            client_fds,
                        ),
                        Err(err) => (Err(err), Vec::new()),
                    };
                }

                let allocated = match allocate_swapchain_backing(
                    self.swapchain_alloc_mode,
                    req.width,
                    req.height,
                    req.format,
                    req.array_size,
                ) {
                    Ok(a) => a,
                    Err(err) => return (Err(err), Vec::new()),
                };
                let client_fds = match dup_fds_cloexec(&allocated.server_fds) {
                    Ok(fds) => fds,
                    Err(err) => {
                        return (
                            Err(RenderRpcError::Internal {
                                detail: format!("failed to duplicate swapchain FD: {err}"),
                            }),
                            Vec::new(),
                        );
                    }
                };
                match self.openxr_registry.create_swapchain_with_fds(
                    req.session_id,
                    &allocated.backing,
                    allocated.server_fds,
                ) {
                    Ok(swapchain_id) => (
                        ok_resp(RenderOkEnvelope::CreateSwapchain(CreateSwapchainOk {
                            swapchain_id,
                            backing: allocated.backing,
                        })),
                        client_fds,
                    ),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::DestroySwapchain(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self
                    .openxr_registry
                    .destroy_swapchain(req.session_id, req.swapchain_id)
                {
                    Ok(()) => (
                        ok_resp(RenderOkEnvelope::DestroySwapchain(DestroySwapchainOk)),
                        Vec::new(),
                    ),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::AcquireSwapchainImage(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self
                    .openxr_registry
                    .swapchain_mut(req.session_id, req.swapchain_id)
                    .and_then(SwapchainSlotTracker::acquire)
                {
                    Ok(slot_index) => (
                        ok_resp(RenderOkEnvelope::AcquireSwapchainImage(
                            AcquireSwapchainImageOk { slot_index },
                        )),
                        Vec::new(),
                    ),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::WaitSwapchainImage(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self
                    .openxr_registry
                    .swapchain_mut(req.session_id, req.swapchain_id)
                    .and_then(SwapchainSlotTracker::try_wait_acquired)
                {
                    Ok(WaitSlotStatus::Ready(slot_index)) => (
                        ok_resp(RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                            slot_index,
                            timed_out: false,
                        })),
                        Vec::new(),
                    ),
                    Ok(WaitSlotStatus::PendingConsumer(slot_index)) => (
                        ok_resp(RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                            slot_index,
                            timed_out: true,
                        })),
                        Vec::new(),
                    ),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::ReleaseSwapchainImage(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self
                    .openxr_registry
                    .swapchain_mut(req.session_id, req.swapchain_id)
                    .and_then(SwapchainSlotTracker::release)
                {
                    Ok(released_slot_index) => (
                        ok_resp(RenderOkEnvelope::ReleaseSwapchainImage(
                            ReleaseSwapchainImageOk {
                                released_slot_index,
                            },
                        )),
                        Vec::new(),
                    ),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::WaitFrame(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self
                    .openxr_registry
                    .wait_frame(req.session_id, self.display_period_ns)
                {
                    Ok(ok) => (ok_resp(RenderOkEnvelope::WaitFrame(ok)), Vec::new()),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::BeginFrame(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self.openxr_registry.begin_frame(req.session_id) {
                    Ok(ok) => (ok_resp(RenderOkEnvelope::BeginFrame(ok)), Vec::new()),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::EndFrame(req) => {
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    drop(received_fds);
                    return (Err(err), Vec::new());
                }
                if req.sync.has_acquire_fence_fd && received_fds.is_empty() {
                    return (
                        Err(RenderRpcError::ProtocolViolation {
                            detail: "EndFrame declared an acquire fence FD, but no SCM_RIGHTS FD was received"
                                .to_owned(),
                        }),
                        Vec::new(),
                    );
                }
                let sync_fd = if req.sync.has_acquire_fence_fd {
                    received_fds.into_iter().next()
                } else {
                    drop(received_fds);
                    None
                };

                let swapchain_ids: Vec<u64> = req
                    .layers
                    .iter()
                    .flat_map(|layer| layer.views.iter().map(|v| v.sub_image.swapchain_id))
                    .collect();
                match self.openxr_registry.end_frame(
                    req.session_id,
                    &swapchain_ids,
                    self.frame_consume_mode,
                ) {
                    Ok(ok) => {
                        let has_vr_worker = self
                            .authorized_session()
                            .is_some_and(|s| s.wireless.vr_worker.is_some());
                        if self.frame_consume_mode != FrameConsumeMode::Immediate
                            && (has_vr_worker || self.openxr_frame_tx.is_some())
                        {
                            let mut vulkan_slots = Vec::with_capacity(ok.in_flight_slots.len());
                            for &(sc_id, slot_idx) in &ok.in_flight_slots {
                                if let Some(vk_imgs) = self
                                    .openxr_registry
                                    .swapchain_vulkan_images(req.session_id, sc_id)
                                {
                                    vulkan_slots.push((sc_id, slot_idx, vk_imgs));
                                }
                            }
                            let mut layers = req.layers;
                            if let Some(snap) = self
                                .authorized_session()
                                .map(|s| s.tracking_ingestor.latest_vr_pose_snapshot())
                                && snap.valid
                            {
                                for layer in &mut layers {
                                    if layer.render_head_pose.is_none() && layer.views.len() >= 2 {
                                        let (quat, pos) =
                                            crate::wireless_stream::extract_vr_render_pose(
                                                &layer.views[0],
                                                &layer.views[1],
                                                &snap,
                                            );
                                        layer.render_head_pose =
                                            Some(pico_ipc::render::RenderHeadPoseDesc {
                                                orientation_xyzw: quat,
                                                position_xyz: pos,
                                                hmd_timestamp_ns: snap.hmd_timestamp_ns,
                                                host_sample_time_ns: snap.host_received_at_ns,
                                            });
                                    } else if let Some(hp) = layer.render_head_pose.as_mut() {
                                        if hp.hmd_timestamp_ns == 0 {
                                            hp.hmd_timestamp_ns = snap.hmd_timestamp_ns;
                                        }
                                        if hp.host_sample_time_ns == 0 {
                                            hp.host_sample_time_ns = snap.host_received_at_ns;
                                        }
                                    }
                                }
                            }
                            let submitted = SubmittedOpenXrFrame {
                                session_id: req.session_id,
                                display_time: req.display_time,
                                layers,
                                in_flight_slots: ok.in_flight_slots.clone(),
                                vulkan_slots,
                                sync_fd,
                            };

                            // 当 `vr_worker` 活跃且存在在途 Swapchain 槽位时，独占移交 `vr_worker`，
                            // 绝不在 `vr_worker` 满队列时静默退回默认排空器 `openxr_frame_tx`。
                            enum EndFrameRoute {
                                HandledByVr(Result<(), SubmittedOpenXrFrame>),
                                DefaultConsumer(SubmittedOpenXrFrame),
                            }
                            let route = if !submitted.in_flight_slots.is_empty()
                                && let Some(vr_worker) = self
                                    .authorized_session()
                                    .and_then(|s| s.wireless.vr_worker.as_ref())
                            {
                                EndFrameRoute::HandledByVr(vr_worker.try_submit_frame(submitted))
                            } else {
                                EndFrameRoute::DefaultConsumer(submitted)
                            };

                            match route {
                                EndFrameRoute::HandledByVr(Ok(())) => {}
                                EndFrameRoute::HandledByVr(Err(rejected)) => {
                                    self.reclaim_rejected_vr_frame(rejected);
                                }
                                EndFrameRoute::DefaultConsumer(frame) => {
                                    if let Some(frame_tx) = &self.openxr_frame_tx {
                                        if let Err(err) = frame_tx.try_send(frame) {
                                            tracing::warn!(
                                                ?err,
                                                "OpenXR frame consumer queue full or closed; releasing in-flight slot"
                                            );
                                            for &(sc_id, slot_idx) in &ok.in_flight_slots {
                                                let _ = self.openxr_registry.complete_consume(
                                                    req.session_id,
                                                    sc_id,
                                                    slot_idx,
                                                );
                                            }
                                        }
                                    } else {
                                        for &(sc_id, slot_idx) in &ok.in_flight_slots {
                                            let _ = self.openxr_registry.complete_consume(
                                                req.session_id,
                                                sc_id,
                                                slot_idx,
                                            );
                                        }
                                    }
                                }
                            }
                        } else if self.frame_consume_mode == FrameConsumeMode::DeferredAutoDrain {
                            for &(sc_id, slot_idx) in &ok.in_flight_slots {
                                let _ = self.openxr_registry.complete_consume(
                                    req.session_id,
                                    sc_id,
                                    slot_idx,
                                );
                            }
                        }
                        (ok_resp(RenderOkEnvelope::EndFrame(ok)), Vec::new())
                    }
                    Err(err) => (Err(err), Vec::new()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::compute_predicted_display_time_ns;

    #[test]
    fn wait_frame_returns_current_monotonic_time_with_strict_1ns_monotonic_guard() {
        let t0: i64 = 50_000_000_000;
        assert_eq!(compute_predicted_display_time_ns(t0, 0), t0);
        // 同一纳秒或时钟回退时仅做 +1ns 严格递增保底，不推前未来整周期
        assert_eq!(compute_predicted_display_time_ns(t0, t0), t0 + 1);
        assert_eq!(compute_predicted_display_time_ns(t0 - 100, t0 + 1), t0 + 2);
        // 正常下一帧直出当前 now_ns
        let t1 = t0 + 11_111_111;
        assert_eq!(compute_predicted_display_time_ns(t1, t0 + 2), t1);
    }
}
