use std::fs;
use std::time::Duration;

use pico_gui::agent_launcher::{LaunchAgentOutcome, launch_resolved_agent_and_wait};
use pico_gui::ipc_client::{ControlClientConfig, ControlIpcClient, ControlLinkStatus};
use pico_gui::lifecycle::parse_smoke_exit_ms_env;
use pico_gui::state::{
    AgentControlState, AgentLifecyclePhase, AgentServiceStatus, StopRequestOutcome,
};
use pico_ipc::control::DaemonStateView;
use pico_ipc::runtime_dir::{RuntimePaths, SingleInstanceLock};
use pico_ipc::version::IpcVersion;

use crate::harness::{
    DetachedPidGuard, ENV_AND_PROC_LOCK, EnvRestoreGuard, list_zombie_children,
    locate_or_build_agent_binary, wait_pid_gone_and_reaped,
};

// =============================================================================
// 6. 打开 pico-gui 单次自动拉起与手点「停止后台」后不重拉状态机及真实跨进程验证
// =============================================================================

#[test]
fn startup_autostart_triggers_at_most_once_and_never_restarts_after_manual_stop_or_disconnect() {
    let connecting = ControlLinkStatus::Connecting;
    let offline1 = ControlLinkStatus::OfflineReconnecting {
        attempt: 1,
        next_retry_ms: 300,
        last_error: "No such file".to_owned(),
    };
    let offline2 = ControlLinkStatus::OfflineReconnecting {
        attempt: 2,
        next_retry_ms: 600,
        last_error: "No such file".to_owned(),
    };
    let online = ControlLinkStatus::Connected {
        negotiated_version: IpcVersion::CURRENT,
    };
    let idle_daemon = DaemonStateView::default();

    // (a) 冷启动未运行：Connecting 等待 -> 首次 OfflineReconnecting 触发自动拉起 -> 连上 -> 手点停止后绝不重拉，但允许手动再启
    let mut ctrl = AgentControlState::default();
    ctrl.on_link_status_changed(&connecting);
    assert!(
        !ctrl.take_startup_autostart(&connecting),
        "首次连接结果未出（Connecting）时不得提前触发或消费自动拉起"
    );

    ctrl.on_link_status_changed(&offline1);
    assert!(
        ctrl.take_startup_autostart(&offline1),
        "首次连接失败进入 OfflineReconnecting 时应触发自动拉起"
    );
    assert!(ctrl.begin_start(&offline1));
    assert_eq!(ctrl.service_status(&offline1), AgentServiceStatus::Starting);
    assert!(
        !ctrl.take_startup_autostart(&offline2),
        "单次自动拉起消费后不得二次触发"
    );

    ctrl.on_link_status_changed(&online);
    ctrl.finish_start(Ok(()), &online);
    assert_eq!(ctrl.service_status(&online), AgentServiceStatus::Online);

    assert_eq!(
        ctrl.request_stop(&online, &idle_daemon),
        StopRequestOutcome::ProceedImmediately
    );
    ctrl.finish_stop_command(Ok(()), &online);
    ctrl.on_link_status_changed(&offline1);
    assert_eq!(ctrl.service_status(&offline1), AgentServiceStatus::Stopped);
    assert!(
        !ctrl.take_startup_autostart(&offline1),
        "用户手点停止后台后绝不能自动重新拉起"
    );
    assert!(
        !ctrl.take_startup_autostart(&offline2),
        "后续离线重连退避期间也绝不能自动重拉"
    );
    assert!(
        ctrl.can_start(&offline2) && ctrl.begin_start(&offline2),
        "停止后用户手动点击启动按钮仍须正常可用"
    );

    // (b) 打开时后台已在线：首次 Connected 直接消费自动拉起检查；之后后台在外部退出断线也不得循环自动重拉
    let mut ctrl_already_up = AgentControlState::default();
    ctrl_already_up.on_link_status_changed(&connecting);
    assert!(!ctrl_already_up.take_startup_autostart(&connecting));
    ctrl_already_up.on_link_status_changed(&online);
    assert!(
        !ctrl_already_up.take_startup_autostart(&online),
        "启动时后台已在线不得重复拉起"
    );
    ctrl_already_up.on_link_status_changed(&offline1);
    assert!(
        !ctrl_already_up.take_startup_autostart(&offline1),
        "运行中途后台外部退出断线后不得自动循环重拉"
    );

    // (c) 打开时首次自动拉起失败：保留错误提示供用户手动点重试，后续重连退避绝不死循环重复拉起
    let mut ctrl_launch_err = AgentControlState::default();
    ctrl_launch_err.on_link_status_changed(&offline1);
    assert!(ctrl_launch_err.take_startup_autostart(&offline1));
    assert!(ctrl_launch_err.begin_start(&offline1));
    ctrl_launch_err.finish_start(Err("未找到后台服务程序".to_owned()), &offline1);
    assert_eq!(ctrl_launch_err.phase, AgentLifecyclePhase::Idle);
    assert_eq!(
        ctrl_launch_err.last_error.as_deref(),
        Some("未找到后台服务程序")
    );
    ctrl_launch_err.on_link_status_changed(&offline2);
    assert!(
        !ctrl_launch_err.take_startup_autostart(&offline2),
        "自动拉起失败后后续退避轮询不得重复自动拉起"
    );
    assert!(ctrl_launch_err.can_start(&offline2));

    // (d) Detached 退出态直接消费，绝不拉起
    let mut ctrl_detached = AgentControlState::default();
    ctrl_detached.on_link_status_changed(&ControlLinkStatus::Detached);
    assert!(!ctrl_detached.take_startup_autostart(&offline1));
}

#[test]
fn parse_smoke_exit_ms_env_and_smoke_mode_skips_startup_autostart_while_keeping_manual_start() {
    assert_eq!(parse_smoke_exit_ms_env(None), None);
    assert_eq!(parse_smoke_exit_ms_env(Some("")), None);
    assert_eq!(parse_smoke_exit_ms_env(Some("   \t  ")), None);
    assert_eq!(parse_smoke_exit_ms_env(Some("invalid")), None);
    assert_eq!(parse_smoke_exit_ms_env(Some("-100")), None);
    assert_eq!(parse_smoke_exit_ms_env(Some("0")), Some(0));
    assert_eq!(parse_smoke_exit_ms_env(Some("  1200  ")), Some(1200));

    let connecting = ControlLinkStatus::Connecting;
    let offline = ControlLinkStatus::OfflineReconnecting {
        attempt: 1,
        next_retry_ms: 300,
        last_error: "No such file".to_owned(),
    };
    let online = ControlLinkStatus::Connected {
        negotiated_version: IpcVersion::CURRENT,
    };

    // 启用 PICO_GUI_SMOKE_EXIT_MS 时：跳过打开窗口自动拉起，保持 Offline 态且不留孤儿后台，但手动点击启动按钮仍可用
    let smoke_exit_ms = parse_smoke_exit_ms_env(Some(" 800 "));
    let mut smoke_ctrl = AgentControlState::with_startup_autostart(smoke_exit_ms.is_none());
    smoke_ctrl.on_link_status_changed(&connecting);
    assert!(!smoke_ctrl.take_startup_autostart(&connecting));
    smoke_ctrl.on_link_status_changed(&offline);
    assert!(
        !smoke_ctrl.take_startup_autostart(&offline),
        "设置 PICO_GUI_SMOKE_EXIT_MS 时必须跳过打开窗口自动拉起"
    );
    assert_eq!(
        smoke_ctrl.service_status(&offline),
        AgentServiceStatus::Offline,
        "离线冒烟模式下未启动后台时应停留在 Offline 状态供界面验收"
    );
    assert!(
        smoke_ctrl.can_start(&offline) && smoke_ctrl.begin_start(&offline),
        "跳过自动拉起不得禁用手动点击启动按钮"
    );
    assert_eq!(
        smoke_ctrl.service_status(&offline),
        AgentServiceStatus::Starting
    );
    smoke_ctrl.on_link_status_changed(&online);
    smoke_ctrl.finish_start(Ok(()), &online);
    assert_eq!(
        smoke_ctrl.service_status(&online),
        AgentServiceStatus::Online
    );

    // 未设置 PICO_GUI_SMOKE_EXIT_MS（或为空）时：正常启用打开窗口自动拉起
    let normal_smoke = parse_smoke_exit_ms_env(Some(""));
    let mut normal_ctrl = AgentControlState::with_startup_autostart(normal_smoke.is_none());
    normal_ctrl.on_link_status_changed(&offline);
    assert!(normal_ctrl.take_startup_autostart(&offline));
}

#[tokio::test]
async fn real_ipc_startup_autostart_launches_once_and_stays_stopped_after_manual_shutdown() {
    let _serial = ENV_AND_PROC_LOCK.lock().await;
    let agent_bin = locate_or_build_agent_binary();
    let tmp = tempfile::tempdir().unwrap();
    let runtime_dir = tmp.path().join("pico-rs");
    let config_home = tmp.path().join("config");
    fs::create_dir_all(&config_home).unwrap();

    let _env_guard = EnvRestoreGuard::set_isolated(&config_home, tmp.path());

    let paths = RuntimePaths::from_dir(runtime_dir);
    let mut client_cfg = ControlClientConfig::new(paths.gui_socket());
    client_cfg.initial_backoff = Duration::from_millis(40);
    client_cfg.max_backoff = Duration::from_millis(120);
    let (ipc, _log_rx) = ControlIpcClient::spawn(client_cfg);
    let mut link_rx = ipc.link_receiver();
    let mut ctrl = AgentControlState::default();

    // 1) 模拟 ControlPanelView 打开窗口：等待首次连接判定离线并触发唯一一次自动拉起
    let first_offline = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let cur = link_rx.borrow_and_update().clone();
            ctrl.on_link_status_changed(&cur);
            if ctrl.take_startup_autostart(&cur) {
                return cur;
            }
            assert!(
                matches!(cur, ControlLinkStatus::Connecting),
                "未启动后台时首次非 Connecting 状态应触发自动拉起，实际={cur:?}"
            );
            link_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("等待首次离线状态以触发自动拉起超时");

    assert!(ctrl.begin_start(&first_offline));
    let outcome = launch_resolved_agent_and_wait(&agent_bin, &paths, &ipc, Duration::from_secs(8))
        .await
        .expect("自动拉起真实 pico-agent 必须成功建连 gui.sock");
    let agent_pid = match outcome {
        LaunchAgentOutcome::Started { pid } => pid,
        LaunchAgentOutcome::AlreadyOnline => panic!("全新隔离运行时目录不应预先在线"),
    };
    let mut pid_guard = DetachedPidGuard::new(agent_pid);

    let online_link = ipc.link_status();
    assert!(online_link.is_connected());
    ctrl.on_link_status_changed(&online_link);
    ctrl.finish_start(Ok(()), &online_link);
    assert_eq!(
        ctrl.service_status(&online_link),
        AgentServiceStatus::Online
    );

    // 2) 模拟用户手点「停止后台」：发送 ShutdownAgent 优雅退出，随后离线重连轮询期间绝不再自动拉起
    let idle_state = ipc.latest_state().state;
    assert_eq!(
        ctrl.request_stop(&online_link, &idle_state),
        StopRequestOutcome::ProceedImmediately
    );
    ipc.shutdown_agent()
        .await
        .expect("手点停止后台发送 ShutdownAgent 应收到 Ok(())");
    ctrl.finish_stop_command(Ok(()), &ipc.link_status());

    wait_pid_gone_and_reaped(agent_pid, Duration::from_secs(5)).await;
    pid_guard.disarm();

    // 连续观察后续至少 2 轮离线重连状态更新，验证始终保持 Stopped 且 take_startup_autostart 恒为 false
    let mut observed_offline_polls = 0usize;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let cur = link_rx.borrow_and_update().clone();
            ctrl.on_link_status_changed(&cur);
            assert!(
                !ctrl.take_startup_autostart(&cur),
                "手点停止后台后的离线重连轮询绝不能再次触发自动拉起"
            );
            if matches!(cur, ControlLinkStatus::OfflineReconnecting { .. }) {
                assert_eq!(ctrl.service_status(&cur), AgentServiceStatus::Stopped);
                observed_offline_polls += 1;
                if observed_offline_polls >= 2 {
                    break;
                }
            }
            link_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("停止后台后应进入离线重连轮询并保持 Stopped 态");

    assert!(!paths.gui_socket().exists());
    let _lock =
        SingleInstanceLock::acquire(&paths.agent_lock()).expect("停止后不得有后台被偷拉起占锁");
    assert!(list_zombie_children(std::process::id()).is_empty());

    ipc.detach(Some(Duration::from_millis(200))).await;
}
