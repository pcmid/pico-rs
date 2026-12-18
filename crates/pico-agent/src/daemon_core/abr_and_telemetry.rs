use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use pico_ipc::control::{
    ActiveStreamingMode, ConnectionStateView, DaemonStateView, DesktopDisplayStreamStatView,
    DiagnosticFrame, DiagnosticLogEntry, DiagnosticLogLevel, HostInputCaptureStateView,
    StreamingTelemetryView, TrackingTelemetryView, VirtualDisplayStateView,
};
use pico_ipc::time::{MonotonicNs, WallUnixMs};
use pico_protocol::media::{
    compute_auto_rate_panel_qos_ratio, compute_auto_rate_panel_qos_ratio_for_kbps,
};

use super::{DaemonCore, STREAM_PUSH_STALE_WINDOW, TRACKING_POSE_STALE_WINDOW_NS};
use crate::abr::{AbrConfig, AbrController, AbrDecision, AbrSignalSample};
use crate::connection_slot::{ConnectionSlot, HmdLinkTelemetry};
use crate::protocol_session::ActiveTransportHandle;
use crate::udp_probe::UdpProbeStatsUpdate;
use crate::wireless_stream::{
    CompletedOpenXrConsume, WirelessStreamTelemetryUpdate, codec_profile_display_name,
};

impl DaemonCore {
    /// 按当前活跃串流状态与已协商头显下行音频通道启停双向 PipeWire 音频流（直连 `media_tx`，不再每包穿过 `DaemonCore`）。
    pub(super) fn sync_audio_streaming_activation(&mut self) {
        let target = match (&self.connection, &self.active_transport) {
            (ConnectionSlot::Authorized { conn_id, session }, Some(transport))
                if session.wireless.active_mode != ActiveStreamingMode::Idle =>
            {
                if tokio::runtime::Handle::try_current().is_ok() {
                    match (
                        session.wireless.hmd_audio_downlink_channel,
                        transport.clone_media_sender(),
                    ) {
                        (Some(ch), Some(media_tx)) => {
                            Some((*conn_id, session.media_generation(), ch, media_tx))
                        }
                        _ => None,
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        self.audio_bridge.set_direct_media_streaming(target);
    }

    /// 按当前活跃串流模式计算 ABR 用户/协商码率上限（kbps）。
    pub(super) fn current_abr_ceiling_kbps(&self) -> u32 {
        let Some(session) = self.authorized_session() else {
            return 0;
        };
        match session.wireless.active_mode {
            ActiveStreamingMode::Idle => 0,
            ActiveStreamingMode::Desktop => session
                .wireless
                .desktop_tracks
                .iter()
                .map(|t| t.bitrate_kbps)
                .sum::<u32>()
                .max(1_000),
            ActiveStreamingMode::VrStereo => self
                .vr_encode_config
                .per_eye_bitrate_kbps()
                .saturating_mul(2)
                .max(4_000),
        }
    }

    /// 在起流或切模式时初始化/重置 ABR 控制器上下限与网络基线。
    ///
    /// 对齐官方 `PICO Streaming Service.exe`：ABR 自动码率仅用于 VR 游戏串流（受 `game_auto_bitrate` 控制）；
    /// 桌面串流固定关闭 ABR，保持每路显示器协商码率不变。
    pub(super) fn reset_abr_for_active_mode(&mut self) {
        let ceiling = self.current_abr_ceiling_kbps();
        let dropped_baseline = self
            .active_transport
            .as_ref()
            .map_or(0, |t| t.snapshot_send_queue().total_dropped_frames);
        let vr_enabled = self.config_store.streaming.game_auto_bitrate;
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.abr_last_dropped_frames = dropped_baseline;
            session.wireless.abr_last_window_loss_ratio = 0.0;
            match session.wireless.active_mode {
                ActiveStreamingMode::Idle => {
                    session
                        .wireless
                        .abr
                        .configure(false, 60_000, AbrConfig::for_vr());
                }
                ActiveStreamingMode::Desktop => {
                    session
                        .wireless
                        .abr
                        .configure(false, ceiling, AbrConfig::for_desktop());
                }
                ActiveStreamingMode::VrStereo => {
                    session
                        .wireless
                        .abr
                        .configure(vr_enabled, ceiling, AbrConfig::for_vr());
                }
            }
        }
        self.sync_abr_telemetry_fields();
    }

    pub(super) fn desktop_track_scaled_bitrate_kbps(
        &self,
        track_bitrate_kbps: u32,
        target_total_kbps: u32,
    ) -> u32 {
        let ceiling_total: u64 = self.authorized_session().map_or(1, |session| {
            session
                .wireless
                .desktop_tracks
                .iter()
                .map(|t| u64::from(t.bitrate_kbps))
                .sum::<u64>()
                .max(1)
        });
        ((u64::from(track_bitrate_kbps).saturating_mul(u64::from(target_total_kbps)))
            / ceiling_total)
            .max(500)
            .min(u64::from(u32::MAX)) as u32
    }

    /// 返回当前所有活跃桌面编码工作线程已实际应用的目标码率（kbps，供诊断与回归测试查询）。
    pub fn active_desktop_worker_bitrates_kbps(&self) -> BTreeMap<String, u32> {
        let Some(session) = self.authorized_session() else {
            return BTreeMap::new();
        };
        session
            .wireless
            .desktop_workers
            .iter()
            .map(|(did, worker)| (did.clone(), worker.applied_bitrate_kbps()))
            .collect()
    }

    /// 将最新 ABR 决策码率在线下发至活跃视频编码器（桌面按各轨权重比例缩放，VR 双目均分）。
    pub(super) fn apply_abr_target_bitrate_online(&mut self, target_total_kbps: u32) {
        let Some(mode) = self.authorized_session().map(|s| s.wireless.active_mode) else {
            return;
        };
        match mode {
            ActiveStreamingMode::Idle => {}
            ActiveStreamingMode::Desktop => {
                let updates: Vec<(String, u32)> = self
                    .authorized_session()
                    .map(|s| {
                        s.wireless
                            .desktop_tracks
                            .iter()
                            .map(|t| {
                                (
                                    t.display_id.clone(),
                                    self.desktop_track_scaled_bitrate_kbps(
                                        t.bitrate_kbps,
                                        target_total_kbps,
                                    ),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(session) = self.authorized_session() {
                    for (did, scaled) in updates {
                        if let Some(worker) = session.wireless.desktop_workers.get(&did) {
                            worker.update_bitrate(scaled);
                        }
                    }
                }
            }
            ActiveStreamingMode::VrStereo => {
                if let Some(worker) = self
                    .authorized_session()
                    .and_then(|s| s.wireless.vr_worker.as_ref())
                {
                    worker.update_total_bitrate_kbps(target_total_kbps);
                }
            }
        }
    }

    pub(super) fn sync_abr_telemetry_fields(&mut self) {
        let total_bitrate_mbps = self.vr_encode_config.total_bitrate_mbps;
        let Some(session) = self.authorized_session_mut() else {
            return;
        };
        if session.wireless.active_mode == ActiveStreamingMode::Idle {
            session.wireless.streaming_telemetry.abr_active = false;
            session
                .wireless
                .streaming_telemetry
                .abr_ceiling_bitrate_kbps = 0;
            session.wireless.streaming_telemetry.abr_qos_ratio = 0.0;
            return;
        }
        let target_kbps = session.wireless.abr.target_kbps();
        let abr_active = session.wireless.abr.is_active();
        let ceiling_kbps = session.wireless.abr.ceiling_kbps();
        let qos_ratio = match session.wireless.active_mode {
            ActiveStreamingMode::Desktop => compute_auto_rate_panel_qos_ratio_for_kbps(
                session.wireless.last_qos_rx_kbps,
                ceiling_kbps,
            ),
            ActiveStreamingMode::VrStereo => compute_auto_rate_panel_qos_ratio(
                session.wireless.last_qos_rx_kbps,
                total_bitrate_mbps,
            ),
            ActiveStreamingMode::Idle => 0.0,
        };
        let st = &mut session.wireless.streaming_telemetry;
        st.target_bitrate_kbps = target_kbps;
        st.abr_active = abr_active;
        st.abr_ceiling_bitrate_kbps = ceiling_kbps;
        st.abr_qos_ratio = qos_ratio;
    }

    /// 串流期间用户动态修改「自动码率」开关或 VR/桌面码率上限时，立即刷新 ABR 状态并在线同步编码器。
    pub(super) fn sync_abr_settings_and_apply(&mut self) {
        let new_ceiling = self.current_abr_ceiling_kbps();
        let vr_enabled = self.config_store.streaming.game_auto_bitrate;
        let Some((
            mode,
            effective_enabled,
            prev_active,
            prev_target,
            prev_ceiling,
            next_target,
            next_active,
        )) = self.authorized_session_mut().and_then(|session| {
            if session.wireless.active_mode == ActiveStreamingMode::Idle {
                return None;
            }
            let effective_enabled =
                session.wireless.active_mode == ActiveStreamingMode::VrStereo && vr_enabled;
            let prev_active = session.wireless.abr.is_active();
            let prev_target = session.wireless.abr.target_kbps();
            let prev_ceiling = session.wireless.abr.ceiling_kbps();
            let _ = session.wireless.abr.set_enabled(effective_enabled);
            let _ = session.wireless.abr.set_ceiling_kbps(new_ceiling);
            let next_target = session.wireless.abr.target_kbps();
            let next_active = session.wireless.abr.is_active();
            Some((
                session.wireless.active_mode,
                effective_enabled,
                prev_active,
                prev_target,
                prev_ceiling,
                next_target,
                next_active,
            ))
        }) else {
            return;
        };
        if next_target != prev_target {
            self.apply_abr_target_bitrate_online(next_target);
            tracing::info!(
                ?mode,
                enabled = effective_enabled,
                ceiling_kbps = new_ceiling,
                target_kbps = next_target,
                "updated ABR target bitrate after streaming settings change"
            );
        }
        self.sync_abr_telemetry_fields();
        if next_target != prev_target || next_active != prev_active || new_ceiling != prev_ceiling {
            self.push_streaming_telemetry();
            if mode == ActiveStreamingMode::VrStereo
                && (next_target != prev_target || next_active != prev_active)
            {
                self.maybe_send_auto_rate_panel();
            }
        }
    }

    /// 以显式链路与队列信号评估 ABR，并在线同步活跃视频编码器、头显 `autoRatePanel` 与遥测快照（生产与确定性测试共用）。
    pub fn evaluate_abr_with_sample(&mut self, sample: AbrSignalSample) -> AbrDecision {
        let Some((mode, prev_active, decision)) = self.authorized_session_mut().map(|session| {
            let prev_active = session.wireless.abr.is_active();
            let decision = session.wireless.abr.evaluate(sample);
            (session.wireless.active_mode, prev_active, decision)
        }) else {
            let mut fallback = AbrController::default();
            return fallback.evaluate(sample);
        };
        if mode != ActiveStreamingMode::Idle {
            if decision.changed {
                self.apply_abr_target_bitrate_online(decision.target_bitrate_kbps);
                tracing::info!(
                    ?mode,
                    reason = ?decision.reason,
                    active = decision.active,
                    target_kbps = decision.target_bitrate_kbps,
                    ceiling_kbps = decision.ceiling_bitrate_kbps,
                    "ABR adjusted video target bitrate online"
                );
            }
            self.sync_abr_telemetry_fields();
            if decision.changed || prev_active != decision.active {
                self.push_streaming_telemetry();
                if mode == ActiveStreamingMode::VrStereo {
                    self.maybe_send_auto_rate_panel();
                } else {
                    self.publish_state_snapshot();
                }
            }
        }
        decision
    }

    pub(super) fn evaluate_abr_from_transport(
        &mut self,
        rtt_us: Option<u64>,
        window_loss_ratio: f32,
    ) {
        let queue_snap = self
            .active_transport
            .as_ref()
            .map_or_default(ActiveTransportHandle::snapshot_send_queue);
        let Some(dropped_delta) = self.authorized_session_mut().and_then(|session| {
            // 仅 VR 双目串流参与 ABR 自动降码率，桌面模式不降码率
            if session.wireless.active_mode != ActiveStreamingMode::VrStereo {
                return None;
            }
            let delta = queue_snap
                .total_dropped_frames
                .saturating_sub(session.wireless.abr_last_dropped_frames);
            session.wireless.abr_last_dropped_frames = queue_snap.total_dropped_frames;
            Some(delta)
        }) else {
            return;
        };
        let now_ms = MonotonicNs::now_non_negative_us() / 1_000;
        let sample = AbrSignalSample {
            now_ms,
            rtt_us,
            window_loss_ratio,
            queue_depth: queue_snap.depth,
            queue_capacity: queue_snap.capacity,
            queue_dropped_delta: dropped_delta,
            queue_wait_ms: queue_snap.max_wait_ms,
        };
        let _ = self.evaluate_abr_with_sample(sample);
    }

    /// 汇总 `PICOTRK2` 共享内存的追踪在线状态、位姿、帧率、RTT/时钟漂移与手势/眼动状态。
    pub fn build_tracking_telemetry_view(&self) -> TrackingTelemetryView {
        let clock_synced = self.clock_sync.is_synced();
        let aligned_offset_ns = self.clock_sync.aligned_offset_ns().unwrap_or(0);
        let residual_offset_ns = self.clock_sync.residual_offset_ns();
        let clock_drift_ns = self.clock_sync.clock_drift_ns();
        let raw_ntp_offset_ns = self
            .clock_sync
            .last_measurement()
            .map_or(0, |m| m.ntp_offset_ns);
        let Some(reader) = &self.shm_reader else {
            return TrackingTelemetryView {
                ntp_offset_ns: raw_ntp_offset_ns,
                aligned_offset_ns,
                residual_offset_ns,
                clock_synced,
                clock_drift_ns,
                ..TrackingTelemetryView::default()
            };
        };
        let link = reader.read_link_telemetry();
        let effective_ntp_offset_ns = if clock_synced {
            raw_ntp_offset_ns
        } else {
            link.ntp_offset_ns
        };
        if link.session_gen == 0 {
            return TrackingTelemetryView {
                session_generation: 0,
                hmd_online: false,
                tracking_hz: 0.0,
                published_pose_count: 0,
                rtt_us: link.rtt_us,
                ntp_offset_ns: effective_ntp_offset_ns,
                aligned_offset_ns,
                residual_offset_ns,
                clock_synced,
                clock_drift_ns,
                ..TrackingTelemetryView::default()
            };
        }
        let latest_pose = reader.read_latest_pose();
        let configured_hz = if link.display_period_ns > 0 {
            (1_000_000_000.0_f64 / (link.display_period_ns as f64)) as f32
        } else if self.display_period_ns > 0 {
            (1_000_000_000.0_f64 / (self.display_period_ns as f64)) as f32
        } else {
            0.0
        };

        if let Some(pose) = latest_pose
            && link.published_pose_count > 0
        {
            let age_ns = MonotonicNs::now().saturating_sub_ns(pose.sample_time);
            let pose_is_fresh =
                pose.sample_time.as_ns() > 0 && age_ns <= TRACKING_POSE_STALE_WINDOW_NS;
            let measured_hz = self
                .authorized_session()
                .map_or(0.0, |s| s.tracking_ingestor.measured_tracking_hz());
            let tracking_hz = if pose_is_fresh {
                if measured_hz > 0.0 {
                    measured_hz
                } else {
                    configured_hz
                }
            } else {
                0.0
            };
            TrackingTelemetryView {
                session_generation: link.session_gen,
                hmd_online: link.session_gen != 0,
                hmd_position: [
                    pose.hmd.pose.position.x,
                    pose.hmd.pose.position.y,
                    pose.hmd.pose.position.z,
                ],
                hmd_orientation: [
                    pose.hmd.pose.orientation.x,
                    pose.hmd.pose.orientation.y,
                    pose.hmd.pose.orientation.z,
                    pose.hmd.pose.orientation.w,
                ],
                left_controller_online: pose.left_controller.active != 0,
                right_controller_online: pose.right_controller.active != 0,
                tracking_hz,
                published_pose_count: link.published_pose_count,
                rtt_us: link.rtt_us,
                ntp_offset_ns: effective_ntp_offset_ns,
                aligned_offset_ns,
                residual_offset_ns,
                clock_synced,
                clock_drift_ns,
                hand_tracking_active: pose.left_hand.active != 0 || pose.right_hand.active != 0,
                eye_tracking_active: pose.eye_gaze.active != 0,
                face_tracking_active: pose.facial.active != 0,
            }
        } else {
            TrackingTelemetryView {
                session_generation: link.session_gen,
                hmd_online: false,
                tracking_hz: 0.0,
                published_pose_count: link.published_pose_count,
                rtt_us: link.rtt_us,
                ntp_offset_ns: effective_ntp_offset_ns,
                aligned_offset_ns,
                residual_offset_ns,
                clock_synced,
                clock_drift_ns,
                ..TrackingTelemetryView::default()
            }
        }
    }

    /// 构造包含当前精确 `remaining_ms` 倒计时、`openxr_runtime` 与 `tracking_telemetry` 的实时自包含 `DaemonStateView` 快照。
    pub fn build_current_state_view(&self) -> DaemonStateView {
        let now = MonotonicNs::now();
        let mut connection_state = self.connection.to_state_view(now);
        if let (
            ConnectionSlot::Authorized { session, .. },
            ConnectionStateView::Authorized(auth_view),
            Some(reader),
        ) = (&self.connection, &mut connection_state, &self.shm_reader)
        {
            let link = reader.read_link_telemetry();
            if link.session_gen == session.media_generation() && link.session_gen != 0 {
                if auth_view.left_controller_battery_percent.is_none()
                    && link.battery.left_controller_percent > 0
                {
                    auth_view.left_controller_battery_percent =
                        Some(link.battery.left_controller_percent.min(100));
                }
                if auth_view.right_controller_battery_percent.is_none()
                    && link.battery.right_controller_percent > 0
                {
                    auth_view.right_controller_battery_percent =
                        Some(link.battery.right_controller_percent.min(100));
                }
            }
        }
        let host_gpu_name = self.host_gpu_name.clone().or_else(|| {
            self.vulkan_contexts
                .values()
                .next()
                .map(|ctx| ctx.device_name().to_owned())
        });
        let effective_backend_name = self.host_input_capture_backend_name.clone().or_else(|| {
            if self.host_capabilities.desktop_portal.evdev_input_capture {
                Some(
                    crate::host_input_capture::HostInputCaptureTier::LinuxEvdev
                        .backend_name()
                        .to_owned(),
                )
            } else {
                None
            }
        });
        let host_input_capture = HostInputCaptureStateView {
            backend_name: effective_backend_name,
        };
        let virtual_display = VirtualDisplayStateView {
            available: self.virtual_display_manager.is_available(),
            backend_name: self
                .virtual_display_manager
                .backend_name()
                .map(str::to_owned),
        };
        DaemonStateView {
            revision: self.revision,
            manual_detect_endpoint: self.config_store.manual_detect_endpoint.clone(),
            connection_state,
            disconnect_enabled: self.connection.disconnect_enabled(),
            streaming_settings: self.config_store.streaming.clone(),
            connect_policy: self.config_store.sanitized_policy_view(),
            ui_language: self.config_store.ui_language,
            discovered_headsets: self.discovered_headsets.values().cloned().collect(),
            openxr_active_sessions: self.openxr_registry.active_session_count(),
            host_capabilities: self.host_capabilities.clone(),
            host_gpu_name,
            openxr_runtime: self.openxr_switcher.activation_view(
                self.openxr_runtime_last_error.clone(),
                self.config_store.openxr_preferred_runtime(),
            ),
            tracking_telemetry: self.build_tracking_telemetry_view(),
            streaming_telemetry: self.build_streaming_telemetry_view(Instant::now()),
            host_input_capture,
            virtual_display,
        }
    }

    pub fn publish_state_snapshot(&mut self) {
        self.revision = self.revision.saturating_add(1);
        let view = self.build_current_state_view();
        self.tray_controller.sync_state(&view);
        let snapshot = Arc::new(view);
        let revision = self.revision;
        let _ = self.state_tx.send_replace(Arc::clone(&snapshot));
        tracing::trace!(
            revision,
            state = ?snapshot,
            "broadcast latest DaemonStateView snapshot"
        );
    }

    pub fn poll_openxr_runtime_disk_state(&mut self) -> bool {
        let current_oxr = self.openxr_switcher.activation_view(
            self.openxr_runtime_last_error.clone(),
            self.config_store.openxr_preferred_runtime(),
        );
        let oxr_changed = self.state_tx.borrow().openxr_runtime != current_oxr;
        if oxr_changed {
            self.publish_state_snapshot();
            true
        } else {
            false
        }
    }

    pub fn push_diagnostic_log(&mut self, entry: DiagnosticLogEntry) {
        self.gui_clients.retain(|_, sink| sink.push_log(&entry));
    }

    pub fn record_dropped_diagnostic_logs(&mut self, count: u64) {
        if count == 0 {
            return;
        }
        for sink in self.gui_clients.values() {
            sink.add_dropped_logs(count);
        }
    }

    pub fn set_client_log_level(&mut self, client_id: u64, level: DiagnosticLogLevel) -> bool {
        if let Some(sink) = self.gui_clients.get_mut(&client_id) {
            sink.set_log_level(level);
            true
        } else {
            false
        }
    }

    pub fn push_link_telemetry(&mut self, rtt_us: u64, rx_kbps: u32) {
        let frame = DiagnosticFrame::LinkTelemetry {
            timestamp: WallUnixMs::now(),
            rtt_us,
            rx_kbps,
        };
        for sink in self.gui_clients.values() {
            sink.push_link_telemetry(frame.clone());
        }
    }

    pub fn push_tracking_telemetry(&mut self) {
        let telemetry = self.build_tracking_telemetry_view();
        let frame = DiagnosticFrame::TrackingTelemetry {
            timestamp: WallUnixMs::now(),
            telemetry,
        };
        for sink in self.gui_clients.values() {
            sink.push_tracking_telemetry(frame.clone());
        }
    }

    pub fn push_streaming_telemetry(&mut self) {
        let telemetry = self.build_streaming_telemetry_view(Instant::now());
        let frame = DiagnosticFrame::StreamingTelemetry {
            timestamp: WallUnixMs::now(),
            telemetry: Box::new(telemetry),
        };
        for sink in self.gui_clients.values() {
            sink.push_streaming_telemetry(frame.clone());
        }
    }

    pub fn apply_udp_probe_stats(&mut self, update: UdpProbeStatsUpdate) {
        let Some((first_or_toggled, should_eval_abr)) =
            self.authorized_session_mut().map(|session| {
                let first_or_toggled = session.wireless.streaming_telemetry.udp_probe_active
                    != update.active
                    || (update.active
                        && session.wireless.streaming_telemetry.udp_probe_rtt_us == 0);
                session.wireless.streaming_telemetry.udp_probe_rtt_us = update.rtt_us;
                session.wireless.streaming_telemetry.udp_probe_loss_ratio = update.loss_ratio;
                session.wireless.streaming_telemetry.udp_probe_active = update.active;
                session.wireless.abr_last_window_loss_ratio = if update.active {
                    update.window_loss_ratio
                } else {
                    0.0
                };
                let should_eval =
                    update.active && session.wireless.active_mode != ActiveStreamingMode::Idle;
                (first_or_toggled, should_eval)
            })
        else {
            return;
        };
        if should_eval_abr {
            self.evaluate_abr_from_transport(Some(update.rtt_us), update.window_loss_ratio);
        }
        self.push_streaming_telemetry();
        if first_or_toggled {
            self.publish_state_snapshot();
        }
    }

    pub fn apply_wireless_stream_telemetry(&mut self, update: WirelessStreamTelemetryUpdate) {
        let vr_target_fps = self.vr_encode_config.refresh_rate;
        let now = Instant::now();
        let active_mode = match self.authorized_session() {
            Some(s) => s.wireless.active_mode,
            None => return,
        };
        if active_mode != update.mode {
            return;
        }

        let snapshot_changed = match update.mode {
            ActiveStreamingMode::Desktop => {
                let (
                    target_did,
                    is_primary,
                    total_pushed,
                    active_tracks,
                    effective_target_kbps,
                    primary_target_fps,
                    last_hmd_fps,
                    abr_active,
                    abr_ceiling,
                ) = {
                    let Some(session) = self.authorized_session_mut() else {
                        return;
                    };
                    let target_did = update.display_id.clone().or_else(|| {
                        session
                            .wireless
                            .desktop_tracks
                            .first()
                            .map(|t| t.display_id.clone())
                    });
                    if let Some(ref did) = target_did {
                        let prev_pushed = session
                            .wireless
                            .desktop_track_pushed_frames
                            .insert(did.clone(), update.pushed_frame_count)
                            .unwrap_or(0);
                        if update.pushed_frame_count > prev_pushed && update.push_fps > 0.0 {
                            session
                                .wireless
                                .desktop_track_last_frame_at
                                .insert(did.clone(), now);
                            session.wireless.last_stream_frame_at = Some(now);
                        }
                        session
                            .wireless
                            .desktop_track_live_fps
                            .insert(did.clone(), update.push_fps.max(0.0));
                        if let Some(track) = session
                            .wireless
                            .desktop_tracks
                            .iter_mut()
                            .find(|t| t.display_id == *did)
                            && update.visible_width > 0
                            && update.visible_height > 0
                        {
                            track.visible_width = update.visible_width;
                            track.visible_height = update.visible_height;
                            track.coded_width = update.coded_width;
                            track.coded_height = update.coded_height;
                        }
                    }
                    let is_primary = session.wireless.desktop_tracks.len() <= 1
                        || target_did.as_deref()
                            == session
                                .wireless
                                .desktop_tracks
                                .first()
                                .map(|t| t.display_id.as_str());
                    let total_pushed: u64 = session
                        .wireless
                        .desktop_track_pushed_frames
                        .values()
                        .copied()
                        .sum::<u64>()
                        .max(update.pushed_frame_count);
                    let active_tracks = session
                        .wireless
                        .desktop_tracks
                        .len()
                        .max(1)
                        .min(u32::MAX as usize) as u32;
                    let effective_target_kbps = session.wireless.abr.target_kbps();
                    let primary_target_fps = session
                        .wireless
                        .desktop_tracks
                        .first()
                        .map_or(0, |t| t.frame_rate);
                    (
                        target_did,
                        is_primary,
                        total_pushed,
                        active_tracks,
                        effective_target_kbps,
                        primary_target_fps,
                        session.wireless.last_hmd_desktop_fps,
                        session.wireless.abr.is_active(),
                        session.wireless.abr.ceiling_kbps(),
                    )
                };
                let _ = target_did;
                let next_displays = self.build_desktop_display_stats(now);
                let Some(session) = self.authorized_session_mut() else {
                    return;
                };
                let st = &mut session.wireless.streaming_telemetry;
                let displays_structure_changed = st.desktop_displays.len() != next_displays.len()
                    || st
                        .desktop_displays
                        .iter()
                        .zip(&next_displays)
                        .any(|(a, b)| {
                            a.display_name != b.display_name
                                || a.width != b.width
                                || a.height != b.height
                                || a.fps != b.fps
                                || a.target_fps != b.target_fps
                        });
                let push_zeroed = is_primary && st.push_fps > 0.0 && update.push_fps <= 0.0;
                let changed = st.mode != update.mode
                    || st.active_video_tracks != active_tracks
                    || st.codec_name != update.codec_name
                    || st.pushed_frame_count == 0
                    || displays_structure_changed
                    || push_zeroed
                    || (is_primary
                        && (st.visible_width != update.visible_width
                            || st.visible_height != update.visible_height
                            || st.coded_width != update.coded_width
                            || st.coded_height != update.coded_height));
                st.mode = update.mode;
                st.encoder_backend = update.encoder_backend;
                st.codec_name = update.codec_name;
                st.active_video_tracks = active_tracks;
                st.target_fps = primary_target_fps;
                st.hmd_reported_fps = last_hmd_fps;
                st.target_bitrate_kbps = effective_target_kbps;
                st.abr_active = abr_active;
                st.abr_ceiling_bitrate_kbps = abr_ceiling;
                st.pushed_frame_count = total_pushed;
                st.desktop_displays = next_displays;
                if is_primary {
                    st.visible_width = update.visible_width;
                    st.visible_height = update.visible_height;
                    st.coded_width = update.coded_width;
                    st.coded_height = update.coded_height;
                    st.push_fps = update.push_fps.max(0.0);
                    st.push_bitrate_kbps = update.push_bitrate_kbps;
                }
                changed
            }
            ActiveStreamingMode::VrStereo | ActiveStreamingMode::Idle => {
                let Some(session) = self.authorized_session_mut() else {
                    return;
                };
                let prev_pushed = session.wireless.streaming_telemetry.pushed_frame_count;
                if update.pushed_frame_count > prev_pushed && update.push_fps > 0.0 {
                    session.wireless.last_stream_frame_at = Some(now);
                }
                let abr_target = session.wireless.abr.target_kbps();
                let abr_active = session.wireless.abr.is_active();
                let abr_ceiling = session.wireless.abr.ceiling_kbps();
                let st = &mut session.wireless.streaming_telemetry;
                let push_zeroed = st.push_fps > 0.0 && update.push_fps <= 0.0;
                let changed = st.mode != update.mode
                    || st.visible_width != update.visible_width
                    || st.visible_height != update.visible_height
                    || st.coded_width != update.coded_width
                    || st.coded_height != update.coded_height
                    || st.codec_name != update.codec_name
                    || st.pushed_frame_count == 0
                    || push_zeroed;
                st.mode = update.mode;
                st.encoder_backend = update.encoder_backend;
                st.codec_name = update.codec_name;
                st.visible_width = update.visible_width;
                st.visible_height = update.visible_height;
                st.coded_width = update.coded_width;
                st.coded_height = update.coded_height;
                st.active_video_tracks = update.active_video_tracks;
                st.push_fps = update.push_fps.max(0.0);
                st.target_fps = vr_target_fps;
                st.push_bitrate_kbps = update.push_bitrate_kbps;
                st.target_bitrate_kbps = abr_target;
                st.abr_active = abr_active;
                st.abr_ceiling_bitrate_kbps = abr_ceiling;
                st.pushed_frame_count = update.pushed_frame_count;
                st.desktop_displays.clear();
                changed
            }
        };
        self.apply_hmd_link_telemetry_to_view();
        self.push_streaming_telemetry();
        if snapshot_changed {
            self.publish_state_snapshot();
        }
    }

    pub fn complete_vr_openxr_consume(&mut self, done: CompletedOpenXrConsume) {
        for (sc_id, slot_idx) in done.in_flight_slots {
            let _ = self
                .openxr_registry
                .complete_consume(done.session_id, sc_id, slot_idx);
        }
    }

    pub(super) fn resolve_display_friendly_name(&self, display_id: &str) -> String {
        if let Some(session) = self.authorized_session() {
            if let Some(phys) = session
                .physical_displays
                .iter()
                .find(|d| d.display_id == display_id)
            {
                return phys.display_name.clone();
            }
            if let Some((idx, vdisp)) = session
                .virtual_displays
                .iter()
                .enumerate()
                .find(|(_, d)| d.display_id == display_id)
            {
                return session.virtual_display_name_for(&vdisp.display_id, idx);
            }
        }
        display_id.to_owned()
    }

    pub(super) fn current_hmd_link_telemetry(&self) -> Option<&HmdLinkTelemetry> {
        self.authorized_session().map(|s| &s.hmd_link_telemetry)
    }

    pub(super) fn apply_hmd_link_telemetry_to_view(&mut self) {
        let Some(session) = self.authorized_session_mut() else {
            return;
        };
        let link = &session.hmd_link_telemetry;
        let st = &mut session.wireless.streaming_telemetry;
        st.wired_bandwidth = link.wired_bandwidth.clone();
        st.wifi_band = link.wifi_band.clone();
        st.wifi_channel = link.wifi_channel.clone();
        st.wifi_link_speed = link.wifi_link_speed.clone();
        st.wifi_rssi_dbm = link.wifi_rssi_dbm;
        st.wifi_rssi_raw = link.wifi_rssi_raw.clone();
    }

    pub(super) fn build_desktop_display_stats(
        &self,
        now: Instant,
    ) -> Vec<DesktopDisplayStreamStatView> {
        let Some(session) = self.authorized_session() else {
            return Vec::new();
        };
        if session.wireless.active_mode != ActiveStreamingMode::Desktop {
            return Vec::new();
        }
        session
            .wireless
            .desktop_tracks
            .iter()
            .map(|t| {
                let stale = session
                    .wireless
                    .desktop_track_last_frame_at
                    .get(&t.display_id)
                    .is_some_and(|ts| {
                        now.saturating_duration_since(*ts) > STREAM_PUSH_STALE_WINDOW
                    });
                let fps = if stale {
                    0
                } else {
                    match session.wireless.desktop_track_live_fps.get(&t.display_id) {
                        Some(&v) => v.max(0.0).round() as u32,
                        None => t.frame_rate,
                    }
                };
                DesktopDisplayStreamStatView {
                    display_name: self.resolve_display_friendly_name(&t.display_id),
                    width: t.visible_width,
                    height: t.visible_height,
                    fps,
                    target_fps: t.frame_rate,
                }
            })
            .collect()
    }

    pub(super) fn build_streaming_telemetry_view(&self, now: Instant) -> StreamingTelemetryView {
        let Some(session) = self.authorized_session() else {
            return StreamingTelemetryView::default();
        };
        let mut st = session.wireless.streaming_telemetry.clone();
        if let Some(link) = self.current_hmd_link_telemetry() {
            st.wired_bandwidth = link.wired_bandwidth.clone();
            st.wifi_band = link.wifi_band.clone();
            st.wifi_channel = link.wifi_channel.clone();
            st.wifi_link_speed = link.wifi_link_speed.clone();
            st.wifi_rssi_dbm = link.wifi_rssi_dbm;
            st.wifi_rssi_raw = link.wifi_rssi_raw.clone();
        }

        match session.wireless.active_mode {
            ActiveStreamingMode::Desktop => {
                st.target_fps = session
                    .wireless
                    .desktop_tracks
                    .first()
                    .map_or(st.target_fps, |t| t.frame_rate);
                st.hmd_reported_fps = session.wireless.last_hmd_desktop_fps;
                st.desktop_displays = self.build_desktop_display_stats(now);
                let primary_stale = session
                    .wireless
                    .desktop_tracks
                    .first()
                    .and_then(|t| {
                        session
                            .wireless
                            .desktop_track_last_frame_at
                            .get(&t.display_id)
                    })
                    .or(session.wireless.last_stream_frame_at.as_ref())
                    .is_some_and(|ts| {
                        now.saturating_duration_since(*ts) > STREAM_PUSH_STALE_WINDOW
                    });
                if primary_stale {
                    st.push_fps = 0.0;
                    st.push_bitrate_kbps = 0;
                }
            }
            ActiveStreamingMode::VrStereo => {
                st.target_fps = self.vr_encode_config.refresh_rate;
                let stale = session
                    .wireless
                    .last_stream_frame_at
                    .is_some_and(|ts| now.saturating_duration_since(ts) > STREAM_PUSH_STALE_WINDOW);
                if stale {
                    st.push_fps = 0.0;
                    st.push_bitrate_kbps = 0;
                }
            }
            ActiveStreamingMode::Idle => {}
        }
        st
    }

    pub(super) fn sync_stale_stream_fps_and_push(&mut self) {
        if !self
            .authorized_session()
            .is_some_and(|s| s.wireless.active_mode != ActiveStreamingMode::Idle)
        {
            return;
        }
        let now = Instant::now();
        let live = self.build_streaming_telemetry_view(now);
        let decayed = self.authorized_session_mut().is_some_and(|session| {
            let is_decayed = (session.wireless.streaming_telemetry.push_fps > 0.0
                && live.push_fps == 0.0)
                || session
                    .wireless
                    .streaming_telemetry
                    .desktop_displays
                    .iter()
                    .zip(&live.desktop_displays)
                    .any(|(old, new)| old.fps != new.fps);
            if is_decayed {
                session.wireless.streaming_telemetry = live;
                let stale_ids: Vec<String> = session
                    .wireless
                    .desktop_tracks
                    .iter()
                    .filter(|t| {
                        session
                            .wireless
                            .desktop_track_last_frame_at
                            .get(&t.display_id)
                            .is_some_and(|ts| {
                                now.saturating_duration_since(*ts) > STREAM_PUSH_STALE_WINDOW
                            })
                    })
                    .map(|t| t.display_id.clone())
                    .collect();
                for did in stale_ids {
                    session.wireless.desktop_track_live_fps.insert(did, 0.0);
                }
            }
            is_decayed
        });
        if decayed {
            self.push_streaming_telemetry();
            self.publish_state_snapshot();
        }
    }

    pub(super) fn refresh_streaming_telemetry_metadata(&mut self) {
        let now = Instant::now();
        let desktop_displays = self.build_desktop_display_stats(now);
        let vr_cfg = self.vr_encode_config;
        let vr_resolved_codec = self.vr_resolved_codec;
        if let Some(session) = self.authorized_session_mut() {
            let active_mode = session.wireless.active_mode;
            let desktop_codec = session.wireless.desktop_codec;
            let active_video_tracks = session.wireless.desktop_tracks.len() as u32;
            let abr_target = session.wireless.abr.target_kbps();
            let abr_active = session.wireless.abr.is_active();
            let abr_ceiling = session.wireless.abr.ceiling_kbps();
            let hmd_fps = session.wireless.last_hmd_desktop_fps;
            let primary_track = session.wireless.desktop_tracks.first().cloned();

            let st = &mut session.wireless.streaming_telemetry;
            st.mode = active_mode;
            match active_mode {
                ActiveStreamingMode::Idle => {
                    *st = StreamingTelemetryView::default();
                }
                ActiveStreamingMode::Desktop => {
                    st.encoder_backend = "Vulkan Video".to_owned();
                    st.codec_name = codec_profile_display_name(desktop_codec).to_owned();
                    st.active_video_tracks = active_video_tracks;
                    st.target_bitrate_kbps = abr_target;
                    st.abr_active = abr_active;
                    st.abr_ceiling_bitrate_kbps = abr_ceiling;
                    st.hmd_reported_fps = hmd_fps;
                    if let Some(primary) = primary_track {
                        st.visible_width = primary.visible_width;
                        st.visible_height = primary.visible_height;
                        st.coded_width = primary.coded_width;
                        st.coded_height = primary.coded_height;
                        st.target_fps = primary.frame_rate;
                    }
                    st.desktop_displays = desktop_displays;
                }
                ActiveStreamingMode::VrStereo => {
                    let (cw, ch) = vr_cfg.coded_eye_extent();
                    st.encoder_backend = "Vulkan Video".to_owned();
                    st.codec_name = codec_profile_display_name(vr_resolved_codec).to_owned();
                    st.visible_width = vr_cfg.src_eye_width;
                    st.visible_height = vr_cfg.src_eye_height;
                    st.coded_width = cw;
                    st.coded_height = ch;
                    st.active_video_tracks = 2;
                    st.target_fps = vr_cfg.refresh_rate;
                    st.target_bitrate_kbps = abr_target;
                    st.abr_active = abr_active;
                    st.abr_ceiling_bitrate_kbps = abr_ceiling;
                    st.desktop_displays.clear();
                }
            }
        }
        self.apply_hmd_link_telemetry_to_view();
    }
}
