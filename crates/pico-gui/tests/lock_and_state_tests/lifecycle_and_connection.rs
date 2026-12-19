use std::fs;
use std::sync::Arc;

use pico_gui::ipc_client::{ControlLinkStatus, StateSnapshotEnvelope};
use pico_gui::lifecycle::{
    DEFAULT_WINDOW_HEIGHT_PX, DEFAULT_WINDOW_WIDTH_PX, EXIT_CODE_ALREADY_RUNNING, GuiLaunchConfig,
    GuiLockError, MAX_WINDOW_HEIGHT_PX, MAX_WINDOW_WIDTH_PX, MIN_WINDOW_HEIGHT_PX,
    MIN_WINDOW_WIDTH_PX, acquire_gui_instance_lock, parse_window_dimension_env,
    resolve_initial_page_env, resolve_initial_route_env, resolve_initial_window_size,
    runtime_dir_permissions,
};
use pico_gui::state::{
    NavPage, SystemDiagSubTab, WirelessConfirmModalView, compute_disconnect_control_for_locale,
    discovered_headset_display_title_for_locale, is_discovered_headset_connected,
    validate_manual_ipv4_target_for_locale,
};
use pico_ipc::IpcError;
use pico_ipc::control::{
    AuthorizedSessionView, ConnectionStateView, ControlCommand, DaemonStateView,
    DiscoveredHeadsetView, PendingConfirmView, UiLocale, friendly_headset_name,
    parse_manual_peer_endpoint,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::time::{MonotonicNs, WallUnixMs};
use pico_ipc::version::IpcVersion;

#[test]
fn gui_lock_single_instance_nonblocking_exclusive_and_0700_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime_dir = tmp.path().join("nested").join("pico-rs");
    let paths = RuntimePaths::from_dir(runtime_dir);

    // 首次获取应自动创建 0o700 目录并持有排他锁
    let guard1 = acquire_gui_instance_lock(&paths).expect("首次获取 gui.lock 必须成功");
    assert_eq!(runtime_dir_permissions(&paths).unwrap(), 0o700);
    assert_eq!(guard1.lock_path(), paths.gui_lock());
    assert!(guard1.holder_pid() > 0);

    // 并发二次抢锁必须立即被非阻塞拒绝，返回明确退出码
    let err = acquire_gui_instance_lock(&paths).expect_err("二次抢锁必须立即被拒绝");
    assert!(matches!(err, GuiLockError::AlreadyRunning { .. }));
    assert_eq!(
        err.exit_code(),
        std::process::ExitCode::from(EXIT_CODE_ALREADY_RUNNING)
    );

    // 释放首个守卫后可再次成功获锁
    drop(guard1);
    let _guard2 = acquire_gui_instance_lock(&paths).expect("释放后再次获取 gui.lock 应成功");

    // 符号链接运行时目录必须被安全校验拒绝
    let real_dir = tmp.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let link_dir = tmp.path().join("link-runtime");
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
    let symlink_paths = RuntimePaths::from_dir(link_dir);
    let symlink_err = acquire_gui_instance_lock(&symlink_paths).unwrap_err();
    assert!(matches!(
        symlink_err,
        GuiLockError::Ipc(IpcError::UnsafeRuntimeDir { .. })
    ));

    // CLI --runtime-dir 参数解析验证
    let cfg = GuiLaunchConfig::parse_from_args(["pico-gui", "--runtime-dir", "/tmp/custom-pico"])
        .unwrap();
    assert_eq!(
        cfg.resolve_runtime_paths().unwrap().base_dir(),
        std::path::Path::new("/tmp/custom-pico")
    );
}

#[test]
fn wireless_confirm_countdown_disconnect_keepalive_and_manual_ip_validation() {
    let t0 = MonotonicNs::from_raw_ns(10_000_000_000);
    let pending_state = DaemonStateView {
        connection_state: ConnectionStateView::AwaitingWirelessConfirm(PendingConfirmView {
            request_token: 77,
            hmd_name: "PICO Space Pro".to_owned(),
            peer_ip: "192.168.51.16".to_owned(),
            remaining_ms: 24_500,
        }),
        disconnect_enabled: true,
        ..DaemonStateView::default()
    };
    let env = StateSnapshotEnvelope {
        state: Arc::new(pending_state.clone()),
        observed_at: t0,
    };

    let m0 = WirelessConfirmModalView::from_snapshot(&env, t0).unwrap();
    assert_eq!(m0.remaining_ms, 24_500);
    assert_eq!(m0.remaining_secs, 25);
    assert_eq!(
        m0.accept_command(),
        ControlCommand::RespondWirelessConfirm {
            request_token: 77,
            accept: true,
        }
    );
    assert_eq!(
        m0.reject_command(),
        ControlCommand::RespondWirelessConfirm {
            request_token: 77,
            accept: false,
        }
    );

    // 经过 10 秒后倒计时精准递减至 14.5 秒（展示 15 秒）
    let t10 = t0.saturating_add_ns(10_000_000_000);
    let m10 = WirelessConfirmModalView::from_snapshot(&env, t10).unwrap();
    assert_eq!(m10.remaining_ms, 14_500);
    assert_eq!(m10.remaining_secs, 15);

    // 超时后归零不回绕
    let t40 = t0.saturating_add_ns(40_000_000_000);
    let m40 = WirelessConfirmModalView::from_snapshot(&env, t40).unwrap();
    assert_eq!(m40.remaining_ms, 0);
    assert_eq!(m40.remaining_secs, 0);

    // 断开按钮：在线且授权 / 等待确认时启用；空闲保活期(Ch1Idle)、未连接或离线时置灰禁用
    let online_link = ControlLinkStatus::Connected {
        negotiated_version: IpcVersion::CURRENT,
    };
    let offline_link = ControlLinkStatus::OfflineReconnecting {
        attempt: 2,
        next_retry_ms: 600,
        last_error: "Connection refused".to_owned(),
    };

    assert!(
        compute_disconnect_control_for_locale(&online_link, &pending_state, UiLocale::ZhCn).enabled
    );
    assert!(
        !compute_disconnect_control_for_locale(&offline_link, &pending_state, UiLocale::ZhCn)
            .enabled
    );

    let idle_state = DaemonStateView {
        connection_state: ConnectionStateView::Ch1Idle,
        disconnect_enabled: false,
        ..DaemonStateView::default()
    };
    let idle_ctrl =
        compute_disconnect_control_for_locale(&online_link, &idle_state, UiLocale::ZhCn);
    assert!(!idle_ctrl.enabled);
    assert!(idle_ctrl.hint.contains("空闲保活"));

    let auth_state = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO 4 Ultra".to_owned(),
            peer_ip: "192.168.51.20".to_owned(),
            hmd_battery_percent: Some(88),
            left_controller_battery_percent: Some(74),
            right_controller_battery_percent: Some(79),
            is_dp_vr: false,
        }),
        disconnect_enabled: true,
        ..DaemonStateView::default()
    };
    assert!(
        compute_disconnect_control_for_locale(&online_link, &auth_state, UiLocale::ZhCn).enabled
    );
    assert!(
        !compute_disconnect_control_for_locale(&offline_link, &auth_state, UiLocale::ZhCn).enabled
    );

    // 手动 IPv4 输入校验直接与 pico_ipc::control::parse_manual_peer_endpoint 一致
    let ok_ip = validate_manual_ipv4_target_for_locale(" 192.168.51.16 ", UiLocale::ZhCn).unwrap();
    assert_eq!(ok_ip.peer_ip, "192.168.51.16");
    assert_eq!(ok_ip.peer_port, None);
    assert_eq!(
        parse_manual_peer_endpoint(" 192.168.51.16 ").unwrap().1,
        ok_ip.peer_port
    );

    let ok_ip_port =
        validate_manual_ipv4_target_for_locale("10.0.0.10:33263", UiLocale::ZhCn).unwrap();
    assert_eq!(ok_ip_port.peer_ip, "10.0.0.10");
    assert_eq!(ok_ip_port.peer_port, Some(33263));

    for bad in [
        "",
        "192.168.1.1:",
        "192.168.1.1:0",
        "192.168.1.1:70000",
        "[::1]:52766",
        "invalid-host",
    ] {
        assert!(validate_manual_ipv4_target_for_locale(bad, UiLocale::ZhCn).is_err());
        assert!(validate_manual_ipv4_target_for_locale(bad, UiLocale::En).is_err());
    }
}

#[test]
fn discovered_headset_title_fallback_and_connected_matching() {
    assert_eq!(friendly_headset_name("swan"), "PICO Space Pro");

    let named = DiscoveredHeadsetView {
        service_id: "hmd_test0001".to_owned(),
        display_name: Some("PICO Space Pro".to_owned()),
        peer_ip: "192.168.51.16".to_owned(),
        tcp_port: 33263,
        last_seen: WallUnixMs::now(),
    };
    let unnamed_with_sid = DiscoveredHeadsetView {
        service_id: "hmd_test0002".to_owned(),
        display_name: None,
        peer_ip: "192.168.51.17".to_owned(),
        tcp_port: 33263,
        last_seen: WallUnixMs::now(),
    };
    let unnamed_empty_sid = DiscoveredHeadsetView {
        service_id: "   ".to_owned(),
        display_name: Some("  ".to_owned()),
        peer_ip: "192.168.51.18".to_owned(),
        tcp_port: 33263,
        last_seen: WallUnixMs::now(),
    };

    assert_eq!(
        discovered_headset_display_title_for_locale(&named, UiLocale::ZhCn),
        "PICO Space Pro"
    );
    assert_eq!(
        discovered_headset_display_title_for_locale(&unnamed_with_sid, UiLocale::ZhCn),
        "PICO 头显 (hmd_test0002)"
    );
    assert!(
        !discovered_headset_display_title_for_locale(&unnamed_with_sid, UiLocale::ZhCn)
            .contains("未命名头显")
    );
    assert_eq!(
        discovered_headset_display_title_for_locale(&unnamed_empty_sid, UiLocale::ZhCn),
        "PICO 头显"
    );
    assert_eq!(
        discovered_headset_display_title_for_locale(&unnamed_empty_sid, UiLocale::En),
        "PICO Headset"
    );

    let authorized = ConnectionStateView::Authorized(AuthorizedSessionView {
        hmd_name: "PICO Space Pro".to_owned(),
        peer_ip: "192.168.51.16".to_owned(),
        hmd_battery_percent: Some(100),
        left_controller_battery_percent: None,
        right_controller_battery_percent: None,
        is_dp_vr: false,
    });
    assert!(is_discovered_headset_connected(&named, &authorized));
    assert!(!is_discovered_headset_connected(
        &unnamed_with_sid,
        &authorized
    ));
    assert!(!is_discovered_headset_connected(
        &named,
        &ConnectionStateView::Ch1Idle
    ));
    assert!(!is_discovered_headset_connected(
        &named,
        &ConnectionStateView::Disconnected
    ));
}

#[test]
fn window_dimension_and_initial_page_env_parsing_rejects_non_finite_and_non_positive() {
    // 非法/非有限/非正输入一律回退默认值
    let invalid_inputs = [
        None,
        Some(""),
        Some("   "),
        Some("abc"),
        Some("NaN"),
        Some("nan"),
        Some("inf"),
        Some("+inf"),
        Some("-inf"),
        Some("infinity"),
        Some("-infinity"),
        Some("0"),
        Some("-0.0"),
        Some("-100"),
    ];
    for raw in invalid_inputs {
        let w = parse_window_dimension_env(
            raw,
            MIN_WINDOW_WIDTH_PX,
            MAX_WINDOW_WIDTH_PX,
            DEFAULT_WINDOW_WIDTH_PX,
        );
        assert!(w.is_finite());
        assert_eq!(w, DEFAULT_WINDOW_WIDTH_PX, "非法宽度 {raw:?} 应回退默认值");

        let h = parse_window_dimension_env(
            raw,
            MIN_WINDOW_HEIGHT_PX,
            MAX_WINDOW_HEIGHT_PX,
            DEFAULT_WINDOW_HEIGHT_PX,
        );
        assert!(h.is_finite());
        assert_eq!(h, DEFAULT_WINDOW_HEIGHT_PX, "非法高度 {raw:?} 应回退默认值");
    }

    // 越界正有限值安全裁剪到合法区间
    assert_eq!(
        resolve_initial_window_size(Some("320"), Some("240")),
        (MIN_WINDOW_WIDTH_PX, MIN_WINDOW_HEIGHT_PX)
    );
    assert_eq!(
        resolve_initial_window_size(Some("7680"), Some("4320")),
        (MAX_WINDOW_WIDTH_PX, MAX_WINDOW_HEIGHT_PX)
    );
    assert_eq!(
        resolve_initial_window_size(Some(" 1520.5 "), Some(" 880 ")),
        (1520.5, 880.0)
    );
    assert_eq!(
        resolve_initial_window_size(Some("NaN"), Some("inf")),
        (DEFAULT_WINDOW_WIDTH_PX, DEFAULT_WINDOW_HEIGHT_PX)
    );

    // 初始页面环境变量解析（兼容旧名 + 方案 B 新路由）
    assert_eq!(resolve_initial_page_env(None), None);
    assert_eq!(resolve_initial_page_env(Some("")), None);
    assert_eq!(resolve_initial_page_env(Some("unknown")), None);
    assert_eq!(
        resolve_initial_page_env(Some(" CONNECTION ")),
        Some(NavPage::Device)
    );
    assert_eq!(
        resolve_initial_page_env(Some("device")),
        Some(NavPage::Device)
    );
    assert_eq!(
        resolve_initial_page_env(Some("settings")),
        Some(NavPage::Settings)
    );
    assert_eq!(
        resolve_initial_page_env(Some("support")),
        Some(NavPage::Support)
    );
    assert_eq!(
        resolve_initial_route_env(Some("tracking")),
        Some((NavPage::SystemDiag, Some(SystemDiagSubTab::TrackingLink)))
    );
    assert_eq!(
        resolve_initial_route_env(Some("logs")),
        Some((NavPage::SystemDiag, Some(SystemDiagSubTab::DiagnosticLogs)))
    );
    assert_eq!(
        resolve_initial_route_env(Some("system")),
        Some((NavPage::SystemDiag, Some(SystemDiagSubTab::ServiceHardware)))
    );
}
