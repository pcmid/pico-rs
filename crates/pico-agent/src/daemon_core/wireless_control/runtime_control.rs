use pico_ipc::control::{ActiveStreamingMode, StreamingTelemetryView};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::config::{OpenXrRuntimeChoice, PeerConfigPatch, parse_peer_config_json};
use pico_protocol::media::{
    compute_auto_rate_panel_qos_ratio, compute_auto_rate_panel_qos_ratio_for_kbps,
    encode_auto_rate_panel_json,
};
use pico_protocol::messages::{ChangeConfigEvent, SteamVrState};
use pico_protocol::tracking::{SessionControlEvent, encode_session_control_mux_frame};

use crate::connection_slot::ConnectionSlot;
use crate::daemon_core::DaemonCore;
use crate::host_input_capture::HostCaptureDeactivateReason;

impl DaemonCore {
    /// 立即向对端已协商 `ControlTrack` 触发一次 `autoRatePanel` 推送（供定时与集成测试复用）。
    pub fn emit_auto_rate_panel_now(&mut self) {
        self.maybe_send_auto_rate_panel();
    }

    pub(in crate::daemon_core) fn maybe_send_auto_rate_panel(&mut self) {
        let total_bitrate_mbps = self.vr_encode_config.total_bitrate_mbps;
        let mut desktop_telemetry_updated = false;
        let vr_wire_payload = self.authorized_session_mut().and_then(|session| {
            let active = session.wireless.abr.is_active();
            let target_kbps = session.wireless.abr.target_kbps();
            let ceiling_kbps = session.wireless.abr.ceiling_kbps();
            match session.wireless.active_mode {
                ActiveStreamingMode::Idle => None,
                ActiveStreamingMode::Desktop => {
                    // 桌面模式下头显 `streaming_session_device.cpp` 不处理控制轨上的 `ChangeConfigEvent`
                    // （发送会触发 `undefined event= ChangeConfigEvent` 报错），仅按桌面 kbps 上限刷新本地遥测。
                    let qos_ratio = compute_auto_rate_panel_qos_ratio_for_kbps(
                        session.wireless.last_qos_rx_kbps,
                        ceiling_kbps,
                    );
                    let st = &mut session.wireless.streaming_telemetry;
                    st.abr_active = active;
                    st.abr_ceiling_bitrate_kbps = ceiling_kbps;
                    st.abr_qos_ratio = qos_ratio;
                    st.target_bitrate_kbps = target_kbps;
                    desktop_telemetry_updated = true;
                    None
                }
                ActiveStreamingMode::VrStereo => {
                    let ctrl_ch = session.wireless.hmd_control_channel?;
                    let qos_ratio = compute_auto_rate_panel_qos_ratio(
                        session.wireless.last_qos_rx_kbps,
                        total_bitrate_mbps,
                    );
                    let st = &mut session.wireless.streaming_telemetry;
                    st.abr_active = active;
                    st.abr_ceiling_bitrate_kbps = ceiling_kbps;
                    st.abr_qos_ratio = qos_ratio;
                    st.target_bitrate_kbps = target_kbps;
                    Some((ctrl_ch, active, qos_ratio, target_kbps))
                }
            }
        });
        if desktop_telemetry_updated {
            self.publish_state_snapshot();
            return;
        }
        let Some((ctrl_ch, active, qos_ratio, target_kbps)) = vr_wire_payload else {
            return;
        };
        self.publish_state_snapshot();
        let Some(transport) = &self.active_transport else {
            return;
        };
        let json = encode_auto_rate_panel_json(active, qos_ratio, target_kbps);
        let ev = SessionControlEvent::ChangeConfig(ChangeConfigEvent {
            config_json_string: json,
        });
        if let Ok(mux) = encode_session_control_mux_frame(ctrl_ch, &ev) {
            let _ = transport.try_send_control_raw(mux);
        }
    }

    pub(in crate::daemon_core) fn handle_peer_change_config(
        &mut self,
        raw_json: &str,
        is_dp_vr: bool,
    ) {
        let (patches, ignored) = match parse_peer_config_json(raw_json) {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    len = raw_json.len(),
                    err = %err,
                    "ignoring invalid peer ChangeConfigEvent JSON"
                );
                tracing::trace!(
                    target: super::LOG_TARGET,
                    raw_json,
                    "invalid peer ChangeConfigEvent raw JSON payload"
                );
                return;
            }
        };

        if !ignored.is_empty() {
            self.security_stats.ignored_peer_connect_fields = self
                .security_stats
                .ignored_peer_connect_fields
                .saturating_add(ignored.fields.len() as u64);
            tracing::warn!(
                target: super::LOG_TARGET,
                fields = ?ignored.fields,
                "blocked connect.* fields in peer ChangeConfigEvent; HostConnectPolicy unchanged"
            );
        }

        if patches.is_empty() {
            return;
        }

        let target_runtime = patches.iter().rev().find_map(|p| match p {
            PeerConfigPatch::GameRuntime(rt) => Some(*rt),
            _ => None,
        });
        let prev_pref = self.config_store.openxr_preferred_runtime();
        let prev_rollback_runtime = prev_pref.unwrap_or_else(|| {
            if self.openxr_switcher.is_pico_currently_active() {
                OpenXrRuntimeChoice::OpenXr
            } else {
                OpenXrRuntimeChoice::SteamXr
            }
        });
        self.config_store.streaming.apply_peer_patches(&patches);

        if let Some(new_runtime) = target_runtime {
            let needs_runtime_switch = !self
                .openxr_switcher
                .activation_view(None, prev_pref)
                .is_choice_unchanged(new_runtime);
            if needs_runtime_switch {
                match self.openxr_switcher.switch_to(new_runtime) {
                    Ok(()) => {
                        self.openxr_runtime_last_error = None;
                        self.config_store
                            .set_openxr_preferred_runtime(Some(new_runtime));
                    }
                    Err(err) => {
                        tracing::warn!(
                            target: super::LOG_TARGET,
                            ?err,
                            ?new_runtime,
                            "host OpenXR runtime switch failed; rolled back"
                        );
                        self.openxr_runtime_last_error = Some(err.to_string());
                        if let Ok(rollback_json) =
                            PeerConfigPatch::GameRuntime(prev_rollback_runtime)
                                .encode_incremental_wire_json_for_mode(is_dp_vr)
                        {
                            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                                AuthCh1Event::ChangeConfig(ChangeConfigEvent {
                                    config_json_string: rollback_json,
                                }),
                            ));
                        }
                    }
                }
            } else {
                self.config_store
                    .set_openxr_preferred_runtime(Some(new_runtime));
            }
        }

        self.clipboard_sync
            .set_enabled(self.config_store.streaming.desktop_clipboard);
        if !self.config_store.streaming.desktop_clipboard
            && let Some(session) = self.authorized_session_mut()
        {
            session.pending_remote_clipboard_writes.clear();
        }
        self.sync_vr_encode_config_from_streaming();
        self.sync_abr_settings_and_apply();
        self.audio_bridge.update_policy_with_volume(
            self.config_store.streaming.audio_output,
            self.config_store.streaming.audio_mic_enabled,
            self.config_store.streaming.audio_mic_volume_pct,
        );
        let _ = self.config_store.save_atomic();
        self.publish_state_snapshot();
    }

    /// 彻底停止当前会话内桌面/VR 编码推流线程（非阻塞下放 join）、`"PUPB"` UDP 探针并归零无线推流与追踪状态。
    pub fn stop_all_wireless_streaming(&mut self) {
        self.stop_all_wireless_streaming_inner(true);
    }

    pub(in crate::daemon_core) fn stop_all_wireless_streaming_inner(
        &mut self,
        sync_host_input_capture: bool,
    ) {
        self.desktop_input.release_all_pressed();
        self.host_cursor_position.clear();
        if let Some(session) = self.authorized_session_mut() {
            session.cursor_style_tracker.reset();
            session.wireless.cancel_draining_vr_workers();
            session.wireless.retire_all_desktop_workers();
            if let Some(worker) = session.wireless.vr_worker.take() {
                session.wireless.retire_vr_worker(worker);
            }
            session.wireless.last_stream_frame_at = None;
            session.wireless.udp_probe = None;
            session.tracking_ingestor.reset();
            session.wireless.desktop_tracks.clear();
            session.wireless.hmd_audio_downlink_channel = None;
            session.wireless.hmd_control_channel = None;
            session.wireless.hmd_vr_left_channel = None;
            session.wireless.hmd_vr_right_channel = None;
            session.wireless.active_mode = ActiveStreamingMode::Idle;
            session.wireless.steamvr_state = SteamVrState::Standby;
            session.wireless.hmd_launched_vr = false;
            session.wireless.last_qos_rx_kbps = 0;
            session.wireless.last_hmd_desktop_fps = 0;
            session.wireless.abr_last_dropped_frames = 0;
            session.wireless.abr_last_window_loss_ratio = 0.0;
            session.wireless.last_tracking_push_at = None;
            session.wireless.streaming_telemetry = StreamingTelemetryView::default();
        }
        self.collect_retiring_workers();
        self.audio_bridge.set_direct_media_streaming(None);
        self.advance_transport_media_epoch();
        self.apply_hmd_link_telemetry_to_view();
        self.push_streaming_telemetry();
        if sync_host_input_capture {
            self.on_desktop_streaming_stopped();
        }
    }

    pub(in crate::daemon_core) fn on_desktop_streaming_stopped(&mut self) {
        self.host_cursor_position.clear();
        let keep_pure_km = matches!(
            &self.connection,
            ConnectionSlot::Authorized { session, .. } if session.km_reverse_control_only
        );
        if !keep_pure_km && self.is_pch_control_engaged() {
            self.exit_pch_to_local_desktop(false, HostCaptureDeactivateReason::ModeDisabled, true);
        } else {
            self.sync_host_input_capture_config();
        }
    }
}
