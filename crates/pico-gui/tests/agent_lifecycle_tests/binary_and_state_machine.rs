use std::ffi::OsString;
use std::fs;

use pico_gui::agent_launcher::{AgentLaunchError, ENV_AGENT_BIN, resolve_agent_binary_with};
use pico_gui::ipc_client::ControlLinkStatus;
use pico_gui::state::{
    AgentControlState, AgentLifecyclePhase, AgentServiceStatus, AgentStopConfirmState,
    StopCommandFailure, StopRequestOutcome, stop_agent_risk_summary,
};
use pico_ipc::control::{
    AuthorizedSessionView, ConnectionStateView, DaemonStateView, PendingConfirmView,
    TrackingTelemetryView, UiLocale,
};
use pico_ipc::version::IpcVersion;

use crate::harness::write_exec_script;

// =============================================================================
// 1. 可执行文件解析优先级与错误提示单元测试
// =============================================================================

#[test]
fn resolve_agent_binary_enforces_override_sibling_and_path_priority() {
    let tmp = tempfile::tempdir().unwrap();
    let override_dir = tmp.path().join("override");
    let sibling_dir = tmp.path().join("sibling");
    let path_dir_1 = tmp.path().join("path1");
    let path_dir_2 = tmp.path().join("path2");
    fs::create_dir_all(&override_dir).unwrap();
    fs::create_dir_all(&sibling_dir).unwrap();
    fs::create_dir_all(&path_dir_1).unwrap();
    fs::create_dir_all(&path_dir_2).unwrap();

    let override_bin = override_dir.join("custom-agent");
    let sibling_gui = sibling_dir.join("pico-gui");
    let sibling_agent = sibling_dir.join("pico-agent");
    let path_agent_1 = path_dir_1.join("pico-agent");
    let path_agent_2 = path_dir_2.join("pico-agent");

    write_exec_script(&override_bin, "#!/bin/sh\nexit 0\n", 0o755);
    write_exec_script(&sibling_gui, "#!/bin/sh\nexit 0\n", 0o755);
    write_exec_script(&sibling_agent, "#!/bin/sh\nexit 0\n", 0o755);
    write_exec_script(&path_agent_1, "#!/bin/sh\nexit 0\n", 0o644); // 不可执行
    write_exec_script(&path_agent_2, "#!/bin/sh\nexit 0\n", 0o755);

    let joined_path = std::env::join_paths([&path_dir_1, &path_dir_2]).unwrap();

    // 1) 非空 PICO_RS_AGENT_BIN 最高优先，覆盖同目录与 PATH
    let resolved = resolve_agent_binary_with(
        Some(override_bin.as_os_str().to_os_string()),
        Some(sibling_gui.clone()),
        Some(joined_path.clone()),
    )
    .unwrap();
    assert_eq!(resolved, override_bin);

    // 2) 非空 PICO_RS_AGENT_BIN 指向不存在路径 -> 直接报错，绝不静默回退到同目录或 PATH
    let missing_override = tmp.path().join("does-not-exist-agent");
    let err_missing = resolve_agent_binary_with(
        Some(missing_override.as_os_str().to_os_string()),
        Some(sibling_gui.clone()),
        Some(joined_path.clone()),
    )
    .unwrap_err();
    assert!(matches!(
        err_missing,
        AgentLaunchError::OverrideNotFound { .. }
    ));
    assert!(err_missing.user_message().contains(ENV_AGENT_BIN));

    // 3) 非空 PICO_RS_AGENT_BIN 指向不可执行文件 -> 直接报错 PermissionDenied，不回退
    let err_denied = resolve_agent_binary_with(
        Some(path_agent_1.as_os_str().to_os_string()),
        Some(sibling_gui.clone()),
        Some(joined_path.clone()),
    )
    .unwrap_err();
    assert!(matches!(
        err_denied,
        AgentLaunchError::PermissionDenied { .. }
    ));
    assert!(err_denied.user_message().contains("执行权限"));

    // 4) 非空 PICO_RS_AGENT_BIN 指向目录 -> NotRegularFile
    let err_dir = resolve_agent_binary_with(
        Some(override_dir.as_os_str().to_os_string()),
        Some(sibling_gui.clone()),
        Some(joined_path.clone()),
    )
    .unwrap_err();
    assert!(matches!(err_dir, AgentLaunchError::NotRegularFile { .. }));

    // 5) 未设置或空字符串时：优先同目录 pico-agent
    let resolved_empty = resolve_agent_binary_with(
        Some(OsString::new()),
        Some(sibling_gui.clone()),
        Some(joined_path.clone()),
    )
    .unwrap();
    assert_eq!(resolved_empty, sibling_agent);

    // 6) 同目录无 pico-agent 时回退 $PATH（跳过无权限条目命中后续可执行条目）
    fs::remove_file(&sibling_agent).unwrap();
    let resolved_path =
        resolve_agent_binary_with(None, Some(sibling_gui.clone()), Some(joined_path)).unwrap();
    assert_eq!(resolved_path, path_agent_2);

    // 7) $PATH 仅存在不可执行文件 -> 明确返回 PermissionDenied
    let denied_only_path = std::env::join_paths([&path_dir_1]).unwrap();
    let err_path_denied =
        resolve_agent_binary_with(None, Some(sibling_gui.clone()), Some(denied_only_path))
            .unwrap_err();
    assert!(matches!(
        err_path_denied,
        AgentLaunchError::PermissionDenied { .. }
    ));

    // 8) 全部缺失 -> BinaryNotFound
    let empty_dir = tmp.path().join("empty");
    fs::create_dir_all(&empty_dir).unwrap();
    let empty_path = std::env::join_paths([&empty_dir]).unwrap();
    let err_not_found =
        resolve_agent_binary_with(None, Some(sibling_gui), Some(empty_path)).unwrap_err();
    assert_eq!(err_not_found, AgentLaunchError::BinaryNotFound);
    assert!(err_not_found.user_message().contains("未找到后台服务程序"));
}

// =============================================================================
// 2. 启停防重、锁竞争恢复与活跃会话二次确认状态机单元测试
// =============================================================================

#[test]
fn agent_control_state_machine_enforces_debounce_race_recovery_and_stop_confirm() {
    let offline = ControlLinkStatus::OfflineReconnecting {
        attempt: 1,
        next_retry_ms: 300,
        last_error: "No such file".to_owned(),
    };
    let online = ControlLinkStatus::Connected {
        negotiated_version: IpcVersion::CURRENT,
    };

    let mut ctrl = AgentControlState::default();
    assert_eq!(ctrl.service_status(&offline), AgentServiceStatus::Offline);
    assert!(ctrl.can_start(&offline));
    assert!(!ctrl.can_stop(&offline));

    // 启动中防重复点击
    assert!(ctrl.begin_start(&offline));
    assert_eq!(ctrl.phase, AgentLifecyclePhase::Starting);
    assert_eq!(ctrl.service_status(&offline), AgentServiceStatus::Starting);
    assert!(!ctrl.begin_start(&offline), "启动中必须拦截重复点击");

    // 竞态场景：拉起子进程因外部抢锁退出返回 Err，但 gui.sock 已连上在线 -> 必须以在线为准且不卡在报错态
    ctrl.on_link_status_changed(&online);
    ctrl.finish_start(Err("子进程提前退出".to_owned()), &online);
    assert_eq!(ctrl.phase, AgentLifecyclePhase::Idle);
    assert_eq!(ctrl.service_status(&online), AgentServiceStatus::Online);
    assert!(ctrl.last_error.is_none());

    // 启动失败后必须复位回 Idle 允许重试
    let mut ctrl_fail = AgentControlState::default();
    assert!(ctrl_fail.begin_start(&offline));
    ctrl_fail.finish_start(Err("找不到程序".to_owned()), &offline);
    assert_eq!(ctrl_fail.phase, AgentLifecyclePhase::Idle);
    assert_eq!(ctrl_fail.last_error.as_deref(), Some("找不到程序"));
    assert!(ctrl_fail.can_start(&offline), "失败后必须允许再次点击重试");

    // 无活跃头显且无活跃 OpenXR 会话（Disconnected 与 Ch1Idle）-> 直接进入 Stopping 无需弹窗确认
    for idle_conn in [
        ConnectionStateView::Disconnected,
        ConnectionStateView::Ch1Idle,
    ] {
        let idle_daemon = DaemonStateView {
            connection_state: idle_conn,
            openxr_active_sessions: 0,
            ..DaemonStateView::default()
        };
        assert!(stop_agent_risk_summary(&idle_daemon).is_none());
        let mut c = AgentControlState::default();
        assert_eq!(
            c.request_stop(&online, &idle_daemon),
            StopRequestOutcome::ProceedImmediately
        );
        assert_eq!(c.phase, AgentLifecyclePhase::Stopping);
        assert_eq!(c.service_status(&online), AgentServiceStatus::Stopping);
        assert_eq!(
            c.request_stop(&online, &idle_daemon),
            StopRequestOutcome::Ignored,
            "停止中必须禁止重复点击"
        );
        c.finish_stop_command(Ok(()), &online);
        assert_eq!(c.phase, AgentLifecyclePhase::Stopping);
        c.on_link_status_changed(&offline);
        assert_eq!(c.phase, AgentLifecyclePhase::Idle);
        assert!(c.stopped_intentionally);
        assert_eq!(c.service_status(&offline), AgentServiceStatus::Stopped);
        assert!(
            c.last_error.is_none(),
            "主动停止后的预期离线不得出现错误提示"
        );
    }

    // 活跃头显连接（Authorized / AwaitingWirelessConfirm / HandshakingCh0）-> 必须弹出二次确认
    let authorized_daemon = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO Space Pro".to_owned(),
            peer_ip: "192.168.51.16".to_owned(),
            hmd_battery_percent: Some(85),
            left_controller_battery_percent: Some(72),
            right_controller_battery_percent: None,
            is_dp_vr: false,
        }),
        ..DaemonStateView::default()
    };
    let mut c_auth = AgentControlState::default();
    assert_eq!(
        c_auth.request_stop(&online, &authorized_daemon),
        StopRequestOutcome::NeedsConfirmation
    );
    assert_eq!(c_auth.phase, AgentLifecyclePhase::Idle);
    assert!(c_auth.pending_stop_confirm().is_some());
    assert!(
        c_auth
            .pending_stop_confirm()
            .unwrap()
            .risk_lines_for_locale(UiLocale::ZhCn)
            .iter()
            .any(|l| l.contains("PICO Space Pro"))
    );
    c_auth.cancel_stop_confirm();
    assert_eq!(c_auth.stop_confirm, AgentStopConfirmState::Hidden);

    // 活跃 OpenXR 会话（即便头显未连）-> 同样必须弹出二次确认，且确认期间若后台离线自动收起
    let oxr_daemon = DaemonStateView {
        connection_state: ConnectionStateView::Disconnected,
        openxr_active_sessions: 2,
        tracking_telemetry: TrackingTelemetryView::default(),
        ..DaemonStateView::default()
    };
    assert_eq!(
        c_auth.request_stop(&online, &oxr_daemon),
        StopRequestOutcome::NeedsConfirmation
    );
    assert_eq!(
        c_auth
            .pending_stop_confirm()
            .unwrap()
            .active_openxr_sessions,
        2
    );
    // 等待确认期间后台突然离线 -> 自动收起确认框
    c_auth.on_link_status_changed(&offline);
    assert_eq!(c_auth.stop_confirm, AgentStopConfirmState::Hidden);
    assert!(!c_auth.confirm_stop(&offline));

    // 无线确认挂起态 + 确认停止后收到 ExpectedDisconnect 同样按预期离线收敛
    let pending_daemon = DaemonStateView {
        connection_state: ConnectionStateView::AwaitingWirelessConfirm(PendingConfirmView {
            request_token: 9,
            hmd_name: "PICO 4 Ultra".to_owned(),
            peer_ip: "192.168.51.20".to_owned(),
            remaining_ms: 15_000,
        }),
        ..DaemonStateView::default()
    };
    let mut c_pending = AgentControlState::default();
    assert_eq!(
        c_pending.request_stop(&online, &pending_daemon),
        StopRequestOutcome::NeedsConfirmation
    );
    assert!(c_pending.confirm_stop(&online));
    assert_eq!(c_pending.phase, AgentLifecyclePhase::Stopping);
    c_pending.finish_stop_command(Err(StopCommandFailure::ExpectedDisconnect), &offline);
    assert_eq!(c_pending.phase, AgentLifecyclePhase::Idle);
    assert!(c_pending.stopped_intentionally);
    assert!(c_pending.last_error.is_none());
}

#[test]
fn pending_stop_confirm_auto_hides_when_active_sessions_end_and_updates_when_risk_changes() {
    let connected = ControlLinkStatus::Connected {
        negotiated_version: IpcVersion::CURRENT,
    };
    let mut ctrl = AgentControlState::default();

    let state_both = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO Space Pro".to_owned(),
            peer_ip: "192.168.51.16".to_owned(),
            hmd_battery_percent: Some(90),
            left_controller_battery_percent: None,
            right_controller_battery_percent: None,
            is_dp_vr: false,
        }),
        openxr_active_sessions: 2,
        ..DaemonStateView::default()
    };

    assert_eq!(
        ctrl.request_stop(&connected, &state_both),
        StopRequestOutcome::NeedsConfirmation
    );
    let initial_risk = ctrl.pending_stop_confirm().expect("应挂起确认弹窗");
    assert!(initial_risk.active_headset_label.is_some());
    assert_eq!(initial_risk.active_openxr_sessions, 2);

    // 头显先断开，但仍有 1 个 OpenXR 会话活跃 -> 弹窗保持打开且文案实时更新
    let state_only_oxr = DaemonStateView {
        connection_state: ConnectionStateView::Disconnected,
        openxr_active_sessions: 1,
        ..DaemonStateView::default()
    };
    ctrl.on_snapshot_updated(&state_only_oxr);
    let updated_risk = ctrl
        .pending_stop_confirm()
        .expect("仍有活跃 OpenXR 会话时弹窗应继续保留并更新风险");
    assert_eq!(updated_risk.active_headset_label, None);
    assert_eq!(updated_risk.active_openxr_sessions, 1);

    // 全部活跃会话均自然结束 -> 自动收起挂起的停止确认弹窗
    let state_clean = DaemonStateView {
        connection_state: ConnectionStateView::Disconnected,
        openxr_active_sessions: 0,
        tracking_telemetry: TrackingTelemetryView::default(),
        ..DaemonStateView::default()
    };
    ctrl.on_snapshot_updated(&state_clean);
    assert_eq!(ctrl.stop_confirm, AgentStopConfirmState::Hidden);
    assert!(ctrl.pending_stop_confirm().is_none());
}
