use pico_gui::ipc_client::{LinkTelemetrySample, TrackingTelemetrySample};
use pico_gui::state::{
    LogSubscriptionController, LogViewerState, NavPage, SystemDiagSubTab, TrackingMonitorSnapshot,
    format_clock_drift_ms,
};
use pico_ipc::control::{
    AuthorizedSessionView, ConnectionStateView, DaemonStateView, DiagnosticLogEntry,
    DiagnosticLogLevel, OpenXrRuntimeActivationView, OpenXrRuntimeChoice, TrackingTelemetryView,
};
use pico_ipc::time::WallUnixMs;

#[test]
fn tracking_monitor_and_openxr_runtime_activation_view() {
    let daemon = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO Space Pro".to_owned(),
            peer_ip: "192.168.51.16".to_owned(),
            hmd_battery_percent: Some(82),
            left_controller_battery_percent: Some(66),
            right_controller_battery_percent: None,
            is_dp_vr: false,
        }),
        openxr_active_sessions: 1,
        openxr_runtime: OpenXrRuntimeActivationView {
            is_pico_active: false,
            is_steamvr_active: true,
            preferred_runtime: Some(OpenXrRuntimeChoice::SteamXr),
            active_manifest_path: Some("/etc/xdg/openxr/1/active_runtime.json".to_owned()),
            can_rollback: true,
            last_error: None,
            ..OpenXrRuntimeActivationView::default()
        },
        ..DaemonStateView::default()
    };

    let live_tracking = TrackingTelemetrySample {
        timestamp: WallUnixMs::now(),
        telemetry: TrackingTelemetryView {
            session_generation: 5,
            hmd_online: true,
            hmd_position: [0.12, 1.65, -0.30],
            hmd_orientation: [0.0, 0.0, 0.0, 1.0],
            left_controller_online: true,
            right_controller_online: true,
            tracking_hz: 90.0,
            published_pose_count: 1200,
            rtt_us: 3_250,
            ntp_offset_ns: 490_000_000_000,
            aligned_offset_ns: 489_999_920_000,
            residual_offset_ns: 80_000,
            clock_synced: true,
            clock_drift_ns: -1_500_000,
            hand_tracking_active: true,
            eye_tracking_active: true,
            face_tracking_active: true,
        },
    };
    let live_link = LinkTelemetrySample {
        timestamp: WallUnixMs::now(),
        rtt_us: 4_000,
        rx_kbps: 145_000,
    };

    let snap = TrackingMonitorSnapshot::build(&daemon, Some(&live_tracking), Some(live_link), true);
    assert_eq!(snap.telemetry.session_generation, 5);
    assert_eq!(snap.telemetry.published_pose_count, 1200);
    assert!((snap.telemetry.tracking_hz - 90.0).abs() < 0.01);
    assert!((snap.rtt_ms.unwrap() - 3.25).abs() < 0.01);
    assert!((snap.clock_drift_ms.unwrap() - (-1.5)).abs() < 0.01);
    assert_eq!(snap.rx_kbps, Some(145_000));
    assert_eq!(snap.hmd_battery_percent, Some(82));
    assert!(snap.telemetry.left_controller_online);
    assert!(snap.telemetry.right_controller_online);
    assert!(snap.telemetry.hand_tracking_active);
    assert!(snap.telemetry.eye_tracking_active);
    assert_eq!(
        snap.openxr_runtime.effective_active_or_preferred(),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
}

#[test]
fn log_subscription_controller_and_viewer_filtering() {
    let mut sub = LogSubscriptionController::default();
    assert_eq!(sub.active_subscription_level(), DiagnosticLogLevel::Warn);

    // 切到系统与诊断 -> 诊断日志但未手动选择 Debug/Trace 时不自动提级
    assert_eq!(sub.switch_page(NavPage::SystemDiag), None);
    assert_eq!(
        sub.switch_diag_sub_tab(SystemDiagSubTab::DiagnosticLogs),
        None
    );
    assert_eq!(sub.active_subscription_level(), DiagnosticLogLevel::Warn);

    // 主动选 Debug / Trace 时提级
    assert_eq!(
        sub.select_log_level(DiagnosticLogLevel::Debug),
        Some(DiagnosticLogLevel::Debug)
    );
    assert_eq!(
        sub.select_log_level(DiagnosticLogLevel::Trace),
        Some(DiagnosticLogLevel::Trace)
    );

    // 离开诊断日志页立即恢复 Warn
    assert_eq!(
        sub.switch_page(NavPage::Settings),
        Some(DiagnosticLogLevel::Warn)
    );
    assert_eq!(sub.active_subscription_level(), DiagnosticLogLevel::Warn);

    // 重回诊断日志子视图提级到 Debug 后点击重置筛选也立即恢复 Warn
    assert_eq!(sub.switch_page(NavPage::SystemDiag), None);
    assert_eq!(
        sub.switch_diag_sub_tab(SystemDiagSubTab::DiagnosticLogs),
        None
    );
    assert_eq!(
        sub.select_log_level(DiagnosticLogLevel::Debug),
        Some(DiagnosticLogLevel::Debug)
    );
    assert_eq!(sub.reset_filter(), Some(DiagnosticLogLevel::Warn));

    // 日志检索与丢弃计数验证（内部使用 DiagnosticLogLevel::allows）
    let mut viewer = LogViewerState::with_capacity(5);
    viewer.filter_level = DiagnosticLogLevel::Debug;
    viewer.ingest_batch(
        17,
        vec![
            DiagnosticLogEntry {
                timestamp: WallUnixMs::from_raw_ms(1000),
                level: DiagnosticLogLevel::Debug,
                target: "pico_agent::net".to_owned(),
                message: "TCP 握手开始".to_owned(),
            },
            DiagnosticLogEntry {
                timestamp: WallUnixMs::from_raw_ms(1001),
                level: DiagnosticLogLevel::Warn,
                target: "pico_agent::audio".to_owned(),
                message: "音频缓冲抖动".to_owned(),
            },
            DiagnosticLogEntry {
                timestamp: WallUnixMs::from_raw_ms(1002),
                level: DiagnosticLogLevel::Error,
                target: "pico_agent::net".to_owned(),
                message: "对端超时断开".to_owned(),
            },
        ],
    );
    viewer.add_client_dropped(5);
    assert_eq!(viewer.total_dropped_logs(), 22);

    viewer.search_query = "NET".to_owned();
    assert_eq!(viewer.filtered_entries().len(), 2);

    viewer.filter_level = DiagnosticLogLevel::Error;
    assert_eq!(viewer.filtered_entries().len(), 1);
    assert_eq!(viewer.filtered_entries()[0].message, "对端超时断开");

    viewer.clear();
    assert_eq!(viewer.total_entries(), 0);
    assert_eq!(viewer.total_dropped_logs(), 0);
}

#[test]
fn tracking_monitor_handles_unsynced_clock_drift_and_zero_rx_kbps_gating() {
    let daemon = DaemonStateView::default();

    // 1) 未同步且无活跃推流（或收到清零 LinkTelemetry）：时钟漂移、RTT 与接收码率均为 None（界面显示 —）
    let unsynced_tracking = TrackingTelemetrySample {
        timestamp: WallUnixMs::now(),
        telemetry: TrackingTelemetryView {
            session_generation: 1,
            tracking_hz: 0.0,
            rtt_us: 0,
            ntp_offset_ns: 999_000_000_000,
            clock_synced: false,
            clock_drift_ns: 0,
            ..TrackingTelemetryView::default()
        },
    };
    let zero_link = LinkTelemetrySample {
        timestamp: WallUnixMs::now(),
        rtt_us: 0,
        rx_kbps: 0,
    };
    let snap_idle =
        TrackingMonitorSnapshot::build(&daemon, Some(&unsynced_tracking), Some(zero_link), true);
    assert_eq!(snap_idle.clock_drift_ms, None);
    assert_eq!(snap_idle.rtt_ms, None);
    assert_eq!(snap_idle.rx_kbps, None);
    assert_eq!(snap_idle.telemetry.tracking_hz, 0.0);

    // 2) 首包同步完成（基线漂移 0）+ 仅 TrackingTelemetry 携带 RTT：RTT 正常展示，漂移格式化为 "0.00 ms"
    let first_sync = TrackingTelemetrySample {
        timestamp: WallUnixMs::now(),
        telemetry: TrackingTelemetryView {
            session_generation: 1,
            tracking_hz: 0.0,
            rtt_us: 4_340,
            ntp_offset_ns: 120_000_000_000,
            clock_synced: true,
            clock_drift_ns: 0,
            ..TrackingTelemetryView::default()
        },
    };
    let snap_first = TrackingMonitorSnapshot::build(&daemon, Some(&first_sync), None, true);
    assert!((snap_first.rtt_ms.unwrap() - 4.34).abs() < 0.001);
    assert_eq!(snap_first.clock_drift_ms, Some(0.0));
    assert_eq!(
        format_clock_drift_ms(snap_first.clock_drift_ms.unwrap()),
        "0.00 ms"
    );
    assert_eq!(format_clock_drift_ms(-0.001), "0.00 ms");
    assert_eq!(format_clock_drift_ms(0.42), "+0.42 ms");
    assert_eq!(format_clock_drift_ms(-1.5), "-1.50 ms");
    assert_eq!(snap_first.rx_kbps, None);
}

#[test]
fn tracking_monitor_snapshot_resets_to_offline_empty_state_when_service_offline() {
    let daemon = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO Space Pro".to_owned(),
            peer_ip: "192.168.51.16".to_owned(),
            hmd_battery_percent: Some(88),
            left_controller_battery_percent: Some(71),
            right_controller_battery_percent: Some(69),
            is_dp_vr: false,
        }),
        openxr_active_sessions: 2,
        openxr_runtime: OpenXrRuntimeActivationView {
            is_pico_active: true,
            is_steamvr_active: false,
            preferred_runtime: Some(OpenXrRuntimeChoice::OpenXr),
            active_manifest_path: Some("/tmp/pico_active_runtime.json".to_owned()),
            can_rollback: true,
            last_error: None,
            ..OpenXrRuntimeActivationView::default()
        },
        tracking_telemetry: TrackingTelemetryView {
            session_generation: 9,
            hmd_online: true,
            hmd_position: [0.3, 1.6, -0.2],
            hmd_orientation: [0.0, 0.0, 0.0, 1.0],
            left_controller_online: true,
            right_controller_online: true,
            tracking_hz: 90.0,
            published_pose_count: 4_567,
            rtt_us: 3_400,
            ntp_offset_ns: 120_000_000,
            aligned_offset_ns: 119_980_000,
            residual_offset_ns: 20_000,
            clock_synced: true,
            clock_drift_ns: 350_000,
            hand_tracking_active: true,
            eye_tracking_active: true,
            face_tracking_active: false,
        },
        ..DaemonStateView::default()
    };
    let live_tracking = TrackingTelemetrySample {
        timestamp: WallUnixMs::now(),
        telemetry: daemon.tracking_telemetry.clone(),
    };
    let live_link = LinkTelemetrySample {
        timestamp: WallUnixMs::now(),
        rtt_us: 3_400,
        rx_kbps: 150_000,
    };

    // 在线态应正常呈现全部实时遥测与电量
    let online_snap =
        TrackingMonitorSnapshot::build(&daemon, Some(&live_tracking), Some(live_link), true);
    assert_eq!(online_snap.telemetry.published_pose_count, 4_567);
    assert!((online_snap.telemetry.tracking_hz - 90.0).abs() < 0.01);
    assert!(online_snap.rtt_ms.is_some());
    assert!(online_snap.clock_drift_ms.is_some());
    assert_eq!(online_snap.rx_kbps, Some(150_000));
    assert_eq!(online_snap.hmd_battery_percent, Some(88));

    // 停服或离线态（!service.is_online()）：绝不展示旧快照或旧通道中的残留遥测，仅保留静态 OpenXR 清单路径
    let offline_snap =
        TrackingMonitorSnapshot::build(&daemon, Some(&live_tracking), Some(live_link), false);
    assert_eq!(offline_snap.telemetry, TrackingTelemetryView::default());
    assert_eq!(offline_snap.telemetry.tracking_hz, 0.0);
    assert_eq!(offline_snap.telemetry.published_pose_count, 0);
    assert!(!offline_snap.telemetry.hmd_online);
    assert!(!offline_snap.telemetry.left_controller_online);
    assert!(!offline_snap.telemetry.right_controller_online);
    assert!(!offline_snap.telemetry.hand_tracking_active);
    assert!(!offline_snap.telemetry.eye_tracking_active);
    assert!(!offline_snap.telemetry.clock_synced);
    assert_eq!(offline_snap.rtt_ms, None);
    assert_eq!(offline_snap.clock_drift_ms, None);
    assert_eq!(offline_snap.rx_kbps, None);
    assert_eq!(offline_snap.hmd_battery_percent, None);
    assert_eq!(
        offline_snap.openxr_runtime.active_manifest_path.as_deref(),
        Some("/tmp/pico_active_runtime.json")
    );
}
