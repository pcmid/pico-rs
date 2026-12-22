use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{
    GetSteamVrStateResponse, InputDeviceEvent, MOTION_ACTION_BUTTON_PRESS,
    MOTION_ACTION_BUTTON_RELEASE, MOTION_ACTION_DOWN, MOTION_ACTION_HOVER_ENTER,
    MOTION_ACTION_HOVER_EXIT, MOTION_ACTION_HOVER_MOVE, MOTION_ACTION_MOVE, MOTION_ACTION_SCROLL,
    MOTION_ACTION_UP, PchActiveEvent, RpcResult, UpdateSteamVrStateEvent,
    XR_SHELL_SOURCE_DISPLAY_REGION,
};

use crate::clipboard::RemoteClipboardPlan;
use crate::connection_slot::{ConnectionSlot, dispatch_authorized_ch1_event};
use crate::daemon_core::DaemonCore;
use crate::host_input_capture::HostCaptureDeactivateReason;

impl DaemonCore {
    pub(in crate::daemon_core) fn handle_auth_ch1(&mut self, event: AuthCh1Event) {
        if !matches!(self.connection, ConnectionSlot::Authorized { .. }) {
            self.security_stats.blocked_unauth_ch1_events = self
                .security_stats
                .blocked_unauth_ch1_events
                .saturating_add(1);
            let event_name = event.event_name();
            tracing::warn!(
                target: super::LOG_TARGET,
                event = event_name,
                "blocked unauthorized AuthCh1Event while not in authorized session"
            );
            tracing::trace!(
                target: super::LOG_TARGET,
                event = event_name,
                payload = ?event,
                "unauthorized AuthCh1Event full payload"
            );
            return;
        }

        match &event {
            AuthCh1Event::ChangeConfig(cfg_ev) => {
                let is_dp_vr = self.authorized_session().is_some_and(|s| s.is_dp_vr);
                self.handle_peer_change_config(&cfg_ev.config_json_string, is_dp_vr);
            }
            AuthCh1Event::ClipboardUpdate(clip_ev) => {
                let Some(session_gen) = self.active_authorized_session_gen() else {
                    return;
                };
                if self.async_clipboard_io {
                    match self
                        .clipboard_sync
                        .prepare_remote_event(session_gen, clip_ev)
                    {
                        Ok(RemoteClipboardPlan::ApplyToHost(normalized)) => {
                            if let Some(session) = self.authorized_session_mut() {
                                session
                                    .pending_remote_clipboard_writes
                                    .push_back(normalized);
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::debug!(
                                target: super::LOG_TARGET,
                                ?err,
                                "failed to prepare remote clipboard sync event"
                            );
                        }
                    }
                } else if let Err(err) = self.clipboard_sync.on_remote_event(session_gen, clip_ev) {
                    tracing::debug!(
                        target: super::LOG_TARGET,
                        ?err,
                        "failed to process remote clipboard sync event"
                    );
                }
            }
            AuthCh1Event::AddVirtualDisplayRequest(req) => {
                self.handle_add_virtual_display_request(req.clone());
            }
            AuthCh1Event::SetDisplayResolutionRequest(req) => {
                self.handle_set_display_resolution_request(req.clone());
            }
            AuthCh1Event::CloseDisplayRequest(req) => {
                self.handle_close_display_request(req.clone());
            }
            AuthCh1Event::StartDisplayStreamingRequest(req) => {
                self.handle_start_display_streaming_request(req.clone());
            }
            AuthCh1Event::ChangeDisplayStreamingParamRequest(req) => {
                self.handle_change_display_streaming_param_request(req.clone());
            }
            AuthCh1Event::StopDisplayStreamingRequest(req) => {
                self.handle_stop_display_streaming_request(
                    req.request_id.clone(),
                    req.display_id.clone(),
                );
            }
            AuthCh1Event::SetStreamingSessionParamResponse(resp) => {
                self.handle_set_streaming_session_param_response((**resp).clone());
            }
            AuthCh1Event::UpdateDesktopStreamingStatistics(stats) => {
                let (changed, updated_rx) = {
                    let Some(session) = self.authorized_session_mut() else {
                        return;
                    };
                    let prev_fps = session.wireless.last_hmd_desktop_fps;
                    let prev_rx_kbps = session.wireless.last_qos_rx_kbps;
                    session.wireless.last_hmd_desktop_fps = stats.fps;
                    if stats.total_rx_bitrate_kbps > 0 {
                        session.wireless.last_qos_rx_kbps = stats.total_rx_bitrate_kbps;
                    }
                    session.wireless.streaming_telemetry.hmd_reported_fps = stats.fps;
                    let changed =
                        prev_fps != stats.fps || prev_rx_kbps != session.wireless.last_qos_rx_kbps;
                    (changed, stats.total_rx_bitrate_kbps > 0)
                };
                if updated_rx {
                    self.sync_abr_telemetry_fields();
                }
                for item in &stats.display_stats {
                    tracing::trace!(
                        target: super::LOG_TARGET,
                        display_id = item.trimmed_display_id(),
                        w = item.width,
                        h = item.height,
                        fps = stats.fps,
                        rx_kbps = stats.total_rx_bitrate_kbps,
                        "received headset desktop statistics report"
                    );
                }
                if changed {
                    self.push_streaming_telemetry();
                    self.publish_state_snapshot();
                }
            }
            AuthCh1Event::Motion(ev) => {
                tracing::trace!(
                    target: super::LOG_TARGET,
                    display_id = %ev.display_id,
                    action = ev.action,
                    x = ev.norm_x,
                    y = ev.norm_y,
                    axis_type = ev.axis_type,
                    axis_value = ev.axis_value,
                    "received desktop ray / 90Hz reflected motion event"
                );
                let in_pch = self.authorized_session().is_some_and(|s| s.pch_active);
                match ev.action {
                    MOTION_ACTION_HOVER_EXIT => {
                        if let Some(session) = self.authorized_session_mut() {
                            session.pch.in_desktop_window = false;
                        }
                        self.desktop_input.handle_motion_event(ev);
                    }
                    MOTION_ACTION_SCROLL
                    | MOTION_ACTION_HOVER_ENTER
                    | MOTION_ACTION_HOVER_MOVE
                    | MOTION_ACTION_MOVE
                    | MOTION_ACTION_DOWN
                    | MOTION_ACTION_UP
                    | MOTION_ACTION_BUTTON_PRESS
                    | MOTION_ACTION_BUTTON_RELEASE => {
                        if in_pch && let Some(session) = self.authorized_session_mut() {
                            session.pch.in_desktop_window = true;
                        }
                        self.desktop_input.handle_motion_event(ev);
                    }
                    _ => {
                        self.desktop_input.handle_motion_event(ev);
                    }
                }
            }
            AuthCh1Event::XrShellInputButton(ev) => {
                tracing::trace!(
                    target: super::LOG_TARGET,
                    sample_time_ms = ev.sample_time_ms,
                    source_type = ev.source_type,
                    button_id = ev.button_id,
                    active = ev.active,
                    "received headset shell input button event"
                );
                if ev.source_type == XR_SHELL_SOURCE_DISPLAY_REGION
                    && let Some(session) = self.authorized_session_mut()
                {
                    session.pch.in_desktop_window = ev.active;
                }
                self.desktop_input.handle_shell_button_event(ev);
            }
            AuthCh1Event::DynamicCommand(cmd) => {
                if cmd.command == "kbd_forward_on" {
                    let in_pch = self
                        .authorized_session_mut()
                        .map(|session| {
                            session.kbd_forward_on = true;
                            session.pch.pending_kbd_forward_off_reset = false;
                            session.pch_active
                        })
                        .unwrap_or(false);
                    if in_pch && let Some(capture) = &self.host_input_capture {
                        capture.set_keyboard_forward(true);
                    }
                } else if cmd.command == "kbd_forward_off" {
                    let has_capture = self.host_input_capture.is_some();
                    let (was_on, in_pch) = self
                        .authorized_session_mut()
                        .map(|session| {
                            let was_on = session.kbd_forward_on;
                            let in_pch = session.pch_active;
                            session.kbd_forward_on = false;
                            if in_pch && has_capture && was_on {
                                session.pch.pending_kbd_forward_off_reset = true;
                            }
                            (was_on, in_pch)
                        })
                        .unwrap_or((false, false));
                    if in_pch && let Some(capture) = &self.host_input_capture {
                        capture.set_keyboard_forward(false);
                    } else if was_on {
                        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(
                            InputDeviceEvent::keyboard_reset(),
                        )));
                    }
                } else {
                    let (outcome, session_gen, has_active_video_stream) = {
                        let Some(session) = self.authorized_session_mut() else {
                            return;
                        };
                        let outcome = dispatch_authorized_ch1_event(session, &event);
                        if let Some(rx_kbps) = outcome.qos_rx_kbps {
                            session.wireless.last_qos_rx_kbps = rx_kbps;
                        }
                        (
                            outcome,
                            session.media_generation(),
                            session.has_active_video_stream(),
                        )
                    };
                    for env in outcome.outbound_ch1 {
                        self.send_ch1_envelope(&env);
                    }
                    if let Some(rx_kbps) = outcome.qos_rx_kbps {
                        if self.media_gate.is_frame_authorized(session_gen)
                            && has_active_video_stream
                        {
                            let rtt = self.clock_sync.last_measurement().map_or(0, |m| m.rtt_us);
                            self.push_link_telemetry(rtt, rx_kbps);
                        } else {
                            tracing::trace!(
                                target: super::LOG_TARGET,
                                rx_kbps,
                                "drop streaming_qos_sample without streaming session"
                            );
                        }
                    }
                }
            }
            AuthCh1Event::PchRequest(req) => {
                tracing::debug!(
                    target: super::LOG_TARGET,
                    cursor_screen_object_id = req.cursor_screen_object_id,
                    mouse_position_x = req.mouse_position_x,
                    mouse_position_y = req.mouse_position_y,
                    active = req.active,
                    "received PCHRequestEvent from headset"
                );
                if !req.active && self.is_pch_control_engaged() {
                    let (was_pch_requested, was_capture_active) =
                        self.authorized_session().map_or((false, false), |s| {
                            (s.pch.requested_by_pc, s.pch.host_input_capture_active)
                        });
                    tracing::info!(
                        target: super::LOG_TARGET,
                        was_pch_requested,
                        was_capture_active,
                        "headset rejected or cancelled PCH via PCHRequestEvent(active=false); releasing evdev capture and clearing handover buffer"
                    );
                    self.exit_pch_to_local_desktop(
                        true,
                        HostCaptureDeactivateReason::RemoteRequested,
                        true,
                    );
                }
            }
            AuthCh1Event::PchActive(pch) => {
                if pch.active {
                    if self.can_activate_pch() {
                        let (was_pc_handover, buffered_events) =
                            self.authorized_session().map_or((false, 0), |s| {
                                (s.pch.requested_by_pc, s.pch.handover_queue.len())
                            });
                        tracing::info!(
                            target: super::LOG_TARGET,
                            was_pc_handover,
                            buffered_events,
                            "activating PCH unified 3D cursor mode (State B) and echoing PCHActiveEvent(active=true)"
                        );
                        self.enter_pch_state_b(Some(pch.show_cursor));
                    } else {
                        let active_mode = self.authorized_session().map(|s| s.wireless.active_mode);
                        tracing::warn!(
                            target: super::LOG_TARGET,
                            ?active_mode,
                            has_capture = self.host_input_capture.is_some(),
                            tier = ?self.host_input_capture_tier,
                            "cannot activate PCH: Linux evdev /dev/input capture is unavailable (missing /dev/input/event* read permission or input group membership) or VR stereo mode is active; replying PCHActiveEvent(active=false)"
                        );
                        self.clear_pch_runtime_flags();
                        if let Some(session) = self.authorized_session_mut() {
                            session.pch.pending_deactivate_notify = None;
                        }
                        self.apply_desktop_paint_cursors_to_workers();
                        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
                            PchActiveEvent {
                                active: false,
                                show_cursor: false,
                            },
                        )));
                        self.publish_state_snapshot();
                    }
                } else {
                    self.exit_pch_to_local_desktop(
                        true,
                        HostCaptureDeactivateReason::RemoteRequested,
                        true,
                    );
                }
            }
            AuthCh1Event::InputDevice(ev) => {
                tracing::trace!(
                    target: super::LOG_TARGET,
                    device_type = ev.device_type,
                    keycode = ev.keycode,
                    down = ev.down,
                    relative = ?ev.relative,
                    absolute = ?ev.absolute,
                    "received headset input device event"
                );
                self.desktop_input.handle_input_device_event(ev);
            }
            AuthCh1Event::GetSteamVrStateRequest(req) => {
                let req_id = req.request_id.clone();
                let state = self.effective_steamvr_state_for_query();
                self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                    AuthCh1Event::GetSteamVrStateResponse(GetSteamVrStateResponse {
                        request_id: req_id,
                        result: Some(RpcResult::success()),
                        state,
                    }),
                ));
                if state > 0 {
                    self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                        AuthCh1Event::UpdateSteamVrState(UpdateSteamVrStateEvent {
                            steamvr_state: state,
                        }),
                    ));
                }
            }
            AuthCh1Event::OperateGameEnvCheck(_) => {
                self.notify_authorized_game_env_and_steamvr_state();
            }
            AuthCh1Event::LaunchSteamVrRequest(req) => {
                self.handle_launch_steamvr_request(req.request_id.clone());
            }
            AuthCh1Event::StartSteamVrStreamingRequest(req) => {
                self.handle_start_steamvr_streaming_request(req.request_id.clone());
            }
            AuthCh1Event::StopSteamVrStreamingRequest(req) => {
                self.handle_stop_steamvr_streaming_request(req.request_id.clone());
            }
            _ => {
                let (outcome, session_gen, has_active_video_stream) = {
                    let Some(session) = self.authorized_session_mut() else {
                        return;
                    };
                    let outcome = dispatch_authorized_ch1_event(session, &event);
                    if let Some(rx_kbps) = outcome.qos_rx_kbps {
                        session.wireless.last_qos_rx_kbps = rx_kbps;
                    }
                    (
                        outcome,
                        session.media_generation(),
                        session.has_active_video_stream(),
                    )
                };
                for env in outcome.outbound_ch1 {
                    self.send_ch1_envelope(&env);
                }
                if outcome.video_streaming_stopped {
                    self.stop_all_wireless_streaming();
                    if let Err(err) = self.rebind_stage2_inbound_channels(0) {
                        tracing::warn!(
                            target: super::LOG_TARGET,
                            ?err,
                            "failed to rebind Stage 2 base inbound channels after stopping stream"
                        );
                    }
                    let rtt = self.clock_sync.last_measurement().map_or(0, |m| m.rtt_us);
                    self.push_link_telemetry(rtt, 0);
                } else if !outcome.closed_display_ids.is_empty() {
                    self.handle_closed_displays_stream_cleanup(&outcome.closed_display_ids);
                }
                if let Some(rx_kbps) = outcome.qos_rx_kbps {
                    if self.media_gate.is_frame_authorized(session_gen) && has_active_video_stream {
                        let rtt = self.clock_sync.last_measurement().map_or(0, |m| m.rtt_us);
                        self.push_link_telemetry(rtt, rx_kbps);
                    } else {
                        tracing::trace!(
                            target: super::LOG_TARGET,
                            rx_kbps,
                            "drop streaming_qos_sample without streaming session"
                        );
                    }
                }
                if let Some(resize) = outcome.physical_stream_resize {
                    self.apply_live_desktop_resolution_resize(
                        &resize.display_id,
                        resize.width,
                        resize.height,
                    );
                    if let Some(tx) = &self.physical_stream_resize_tx {
                        let _ = tx.try_send(resize);
                    }
                }
                if outcome.hmd_link_telemetry.is_some() {
                    self.apply_hmd_link_telemetry_to_view();
                    self.push_streaming_telemetry();
                }
                if let Some((vdisp_id, width, height)) = outcome.virtual_stream_resize {
                    self.apply_live_desktop_resolution_resize(&vdisp_id, width, height);
                }
                if outcome.state_changed {
                    self.publish_state_snapshot();
                }
            }
        }
    }
}
