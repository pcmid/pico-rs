use std::time::{Duration, Instant};

use pico_ipc::control::ActiveStreamingMode;
use pico_ipc::render::RenderRequestEnvelope;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{SteamVrState, UpdateSteamVrStateEvent};

use crate::daemon_core::DaemonCore;
use crate::openxr_ipc::{RenderServerEvent, SubmittedOpenXrFrame};
use crate::wireless_stream::CompletedOpenXrConsume;

use super::frame_sync::wait_rejected_sync_fd_readable;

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
                    target: super::LOG_TARGET,
                    "OpenXR session recreate grace period expired with 0 active sessions; tearing down VR session"
                );
                self.on_last_openxr_session_exited();
                self.publish_state_snapshot();
            }
        }
    }

    pub(in crate::daemon_core) fn on_first_openxr_session_created(&mut self) {
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.hmd_launched_vr = false;
        }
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

    pub(in crate::daemon_core) fn on_last_openxr_session_exited(&mut self) {
        let Some(mode_and_state) = self
            .authorized_session()
            .map(|s| (s.wireless.active_mode, s.wireless.steamvr_state))
        else {
            return;
        };
        if mode_and_state.0 == ActiveStreamingMode::VrStereo {
            let _ = self.exit_vr_streaming_to_desktop();
        } else if matches!(
            mode_and_state.1,
            SteamVrState::Ready | SteamVrState::Streaming
        ) {
            if let Some(session) = self.authorized_session_mut() {
                session.wireless.steamvr_state = SteamVrState::Standby;
                session.wireless.hmd_launched_vr = false;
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
                let no_clients_left = !self.openxr_registry.has_connected_clients();
                let had_pending_grace = if no_clients_left {
                    self.pending_openxr_session_exit_deadline.take().is_some()
                } else {
                    false
                };
                let vr_still_engaged = self.authorized_session().is_some_and(|s| {
                    !s.wireless.hmd_launched_vr
                        && (s.wireless.active_mode == ActiveStreamingMode::VrStereo
                            || matches!(
                                s.wireless.steamvr_state,
                                SteamVrState::Ready | SteamVrState::Streaming
                            ))
                });
                let should_exit_vr = self.openxr_registry.active_session_count() == 0
                    && ((removed > 0 && prev_count > 0)
                        || had_pending_grace
                        || (no_clients_left && vr_still_engaged));
                if should_exit_vr {
                    self.pending_openxr_session_exit_deadline = None;
                    self.on_last_openxr_session_exited();
                    self.publish_state_snapshot();
                } else if removed > 0 || had_pending_grace {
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

    pub(super) fn reclaim_rejected_vr_frame(&mut self, rejected: SubmittedOpenXrFrame) {
        self.vr_worker_rejected_frames = self.vr_worker_rejected_frames.saturating_add(1);
        tracing::warn!(
            target: super::LOG_TARGET,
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
}
