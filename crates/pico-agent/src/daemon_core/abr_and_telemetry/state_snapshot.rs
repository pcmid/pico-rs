use std::sync::Arc;
use std::time::Instant;

use pico_ipc::control::{
    ConnectionStateView, DaemonStateView, DiagnosticFrame, DiagnosticLogEntry, DiagnosticLogLevel,
    HostInputCaptureStateView, TrackingTelemetryView, VirtualDisplayStateView,
};
use pico_ipc::time::{MonotonicNs, WallUnixMs};

use crate::connection_slot::ConnectionSlot;
use crate::daemon_core::{DaemonCore, TRACKING_POSE_STALE_WINDOW_NS};

impl DaemonCore {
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
            target: super::LOG_TARGET,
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
}
