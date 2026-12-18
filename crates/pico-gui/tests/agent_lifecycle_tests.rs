use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

/// 串行化进程拉起、环境变量隔离与 `/proc` 僵尸检测用例，避免同进程内并行测试互相干扰。
static ENV_AND_PROC_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static BUILT_AGENT_BIN: OnceLock<PathBuf> = OnceLock::new();

struct EnvRestoreGuard {
    prev_cfg: Option<OsString>,
    prev_state: Option<OsString>,
    prev_pico_state: Option<OsString>,
    prev_log_dir: Option<OsString>,
    prev_dbus: Option<OsString>,
    prev_steamvr: Option<OsString>,
    prev_xrizer: Option<OsString>,
}

impl EnvRestoreGuard {
    fn set_isolated(config_home: &Path, tmp_root: &Path) -> Self {
        let prev_cfg = std::env::var_os("XDG_CONFIG_HOME");
        let prev_state = std::env::var_os("XDG_STATE_HOME");
        let prev_pico_state = std::env::var_os("PICO_RS_STATE_DIR");
        let prev_log_dir = std::env::var_os("PICO_RS_LOG_DIR");
        let prev_dbus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS");
        let prev_steamvr = std::env::var_os("PICO_STEAMVR_OPENXR_MANIFEST");
        let prev_xrizer = std::env::var_os("PICO_XRIZER_PATH");
        let state_home = tmp_root.join("state");
        let log_dir = tmp_root.join("logs");
        // SAFETY: 受 `ENV_AND_PROC_LOCK` 互斥保护，且通过 `Drop` 保证异常路径也恢复原环境变量。
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", config_home);
            std::env::set_var("XDG_STATE_HOME", &state_home);
            std::env::remove_var("PICO_RS_STATE_DIR");
            std::env::set_var("PICO_RS_LOG_DIR", &log_dir);
            std::env::set_var("PICO_STEAMVR_OPENXR_MANIFEST", "");
            std::env::set_var("PICO_XRIZER_PATH", "");
            std::env::set_var(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}/no-bus", tmp_root.display()),
            );
        }
        Self {
            prev_cfg,
            prev_state,
            prev_pico_state,
            prev_log_dir,
            prev_dbus,
            prev_steamvr,
            prev_xrizer,
        }
    }
}

impl Drop for EnvRestoreGuard {
    fn drop(&mut self) {
        // SAFETY: 受 `ENV_AND_PROC_LOCK` 互斥保护，恢复测试前原值。
        unsafe {
            match self.prev_cfg.take() {
                Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
            match self.prev_state.take() {
                Some(v) => std::env::set_var("XDG_STATE_HOME", v),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
            match self.prev_pico_state.take() {
                Some(v) => std::env::set_var("PICO_RS_STATE_DIR", v),
                None => std::env::remove_var("PICO_RS_STATE_DIR"),
            }
            match self.prev_log_dir.take() {
                Some(v) => std::env::set_var("PICO_RS_LOG_DIR", v),
                None => std::env::remove_var("PICO_RS_LOG_DIR"),
            }
            match self.prev_dbus.take() {
                Some(v) => std::env::set_var("DBUS_SESSION_BUS_ADDRESS", v),
                None => std::env::remove_var("DBUS_SESSION_BUS_ADDRESS"),
            }
            match self.prev_steamvr.take() {
                Some(v) => std::env::set_var("PICO_STEAMVR_OPENXR_MANIFEST", v),
                None => std::env::remove_var("PICO_STEAMVR_OPENXR_MANIFEST"),
            }
            match self.prev_xrizer.take() {
                Some(v) => std::env::set_var("PICO_XRIZER_PATH", v),
                None => std::env::remove_var("PICO_XRIZER_PATH"),
            }
        }
    }
}

use pico_gui::agent_launcher::{
    AgentLaunchError, ENV_AGENT_BIN, LaunchAgentOutcome, launch_agent_and_wait,
    launch_resolved_agent_and_wait, resolve_agent_binary_with, spawn_detached_agent,
};
use pico_gui::ipc_client::{ControlClientConfig, ControlIpcClient, ControlLinkStatus};
use pico_gui::lifecycle::{parse_smoke_exit_ms_env, runtime_dir_permissions};
use pico_gui::state::{
    AgentControlState, AgentLifecyclePhase, AgentServiceStatus, AgentStopConfirmState,
    StopCommandFailure, StopRequestOutcome, stop_agent_risk_summary,
};
use pico_ipc::IpcError;
use pico_ipc::control::{
    AuthorizedSessionView, ConnectionStateView, DaemonStateView, PendingConfirmView,
    TrackingTelemetryView, UiLocale,
};
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, RuntimePaths, SingleInstanceLock};
use pico_ipc::version::IpcVersion;

fn infer_target_dir_from_exe(exe: &Path) -> Option<PathBuf> {
    if let Some(env_dir) = std::env::var_os("CARGO_TARGET_DIR")
        && !env_dir.is_empty()
    {
        return Some(PathBuf::from(env_dir));
    }
    for ancestor in exe.ancestors().skip(1) {
        let name = ancestor.file_name().and_then(|n| n.to_str())?;
        if matches!(name, "debug" | "release") {
            return ancestor.parent().map(Path::to_path_buf);
        }
    }
    None
}

fn locate_or_build_agent_binary() -> PathBuf {
    BUILT_AGENT_BIN
        .get_or_init(|| {
            let exe = std::env::current_exe().unwrap();
            let mut cmd = Command::new(env!("CARGO"));
            cmd.args([
                "build",
                "-p",
                "pico-agent",
                "--bin",
                "pico-agent",
                "--locked",
            ]);
            if std::env::var_os("CARGO_TARGET_DIR").is_none()
                && let Some(tdir) = infer_target_dir_from_exe(&exe)
            {
                cmd.arg("--target-dir").arg(tdir);
            }
            let status = cmd.status().unwrap();
            assert!(status.success(), "构建 pico-agent 失败");

            let mut out = Vec::new();
            let mut roots: Vec<PathBuf> = exe.ancestors().skip(1).map(Path::to_path_buf).collect();
            if let Some(tdir) = infer_target_dir_from_exe(&exe) {
                roots.push(tdir.join("debug"));
                roots.push(tdir.join("release"));
            }
            for root in roots {
                let p = root.join("pico-agent");
                if p.is_file() {
                    let canon = fs::canonicalize(&p).unwrap_or(p);
                    if !out.iter().any(|(_, existing)| existing == &canon) {
                        let mtime = fs::metadata(&canon)
                            .and_then(|m| m.modified())
                            .unwrap_or(SystemTime::UNIX_EPOCH);
                        out.push((mtime, canon));
                    }
                }
            }
            out.into_iter()
                .max_by(|(t1, p1), (t2, p2)| t1.cmp(t2).then_with(|| p1.cmp(p2)))
                .map(|(_, p)| p)
                .expect("未找到 pico-agent 二进制产物")
        })
        .clone()
}

/// 读取 Linux `/proc/<pid>/stat` 中的进程状态字符（例如 `'S'`/`'R'`/`'Z'`）；进程已退出回收则返回 `None`。
fn proc_state(pid: u32) -> Option<char> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1.trim_start();
    after_comm.chars().next()
}

/// 扫描 `/proc` 下是否存在以 `parent_pid` 为父进程的 `Z`（`<defunct>`）僵尸子进程。
fn list_zombie_children(parent_pid: u32) -> Vec<u32> {
    let mut zombies = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return zombies;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((_, tail)) = stat.rsplit_once(')') else {
            continue;
        };
        let mut fields = tail.split_whitespace();
        let state = fields.next();
        let ppid = fields.next().and_then(|s| s.parse::<u32>().ok());
        if state == Some("Z") && ppid == Some(parent_pid) {
            zombies.push(pid);
        }
    }
    zombies
}

fn is_pid_alive_non_zombie(pid: u32) -> bool {
    // SAFETY: `kill(pid, 0)` 仅探测进程存在性，不发送真实信号。
    let exists = unsafe { libc::kill(pid as libc::pid_t, 0) == 0 };
    if !exists {
        return false;
    }
    !matches!(proc_state(pid), None | Some('Z'))
}

async fn wait_pid_gone_and_reaped(pid: u32, timeout: Duration) {
    tokio::time::timeout(timeout, async {
        loop {
            if proc_state(pid).is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "等待进程 {pid} 退出并完全回收超时，当前 /proc 状态={:?}",
            proc_state(pid)
        )
    });
}

struct DetachedPidGuard(Option<u32>);

impl DetachedPidGuard {
    fn new(pid: u32) -> Self {
        Self(Some(pid))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for DetachedPidGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take()
            && is_pid_alive_non_zombie(pid)
        {
            // SAFETY: 仅在测试失败清理阶段向本测试拉起的独立子进程发送 SIGTERM。
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
    }
}

fn write_exec_script(path: &Path, content: &str, mode: u32) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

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

// =============================================================================
// 3. 真实跨进程集成测试：离线启动 -> 连上 gui.sock -> 优雅停止(退出码 0) + 零僵尸
// =============================================================================

#[tokio::test]
async fn real_offline_launch_connect_and_graceful_shutdown_zero_zombie() {
    let _serial = ENV_AND_PROC_LOCK.lock().await;
    let agent_bin = locate_or_build_agent_binary();
    let tmp = tempfile::tempdir().unwrap();
    let runtime_dir = tmp.path().join("pico-rs");
    let config_home = tmp.path().join("config");
    fs::create_dir_all(&config_home).unwrap();

    // 隔离配置目录与 D-Bus，不污染宿主机真实运行目录与系统托盘
    let _env_guard = EnvRestoreGuard::set_isolated(&config_home, tmp.path());

    let paths = RuntimePaths::from_dir(runtime_dir.clone());
    let mut client_cfg = ControlClientConfig::new(paths.gui_socket());
    client_cfg.initial_backoff = Duration::from_millis(40);
    client_cfg.max_backoff = Duration::from_millis(200);
    let (ipc, _log_rx) = ControlIpcClient::spawn(client_cfg);
    let mut link_rx = ipc.link_receiver();

    // 先确认客户端处于离线重连态
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches!(
                *link_rx.borrow(),
                ControlLinkStatus::OfflineReconnecting { .. }
            ) {
                return;
            }
            link_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("初始未启动 pico-agent 时应进入离线重连态");

    // 通过 spawn_detached_agent 直接拿 exit_rx 校验精确退出码 0，同时经 launch 链路建连
    let spawned = spawn_detached_agent(&agent_bin, &paths).unwrap();
    let agent_pid = spawned.pid;
    let mut pid_guard = DetachedPidGuard::new(agent_pid);
    ipc.trigger_reconnect_now();

    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if link_rx.borrow().is_connected() {
                return;
            }
            if paths.gui_socket().exists() {
                ipc.trigger_reconnect_now();
            }
            let _ = tokio::time::timeout(Duration::from_millis(50), link_rx.changed()).await;
        }
    })
    .await
    .expect("拉起真实 pico-agent 后必须成功建连 gui.sock");

    // 校验主运行目录与 $XDG_STATE_HOME/pico-rs 状态目录权限均为 0700、双 openxr.sock 均在监听且单实例锁有效
    assert_eq!(runtime_dir_permissions(&paths).unwrap(), 0o700);
    let state_paths = RuntimePaths::from_dir(tmp.path().join("state").join("pico-rs"));
    assert_eq!(runtime_dir_permissions(&state_paths).unwrap(), 0o700);
    assert!(state_paths.openxr_socket().exists());
    assert!(matches!(
        SingleInstanceLock::acquire(&paths.agent_lock()),
        Err(IpcError::AlreadyLocked { .. })
    ));

    // 通过 gui.sock 发送 ShutdownAgent，验证先回包 Ok(())、再以退出码 0 退出且零僵尸
    ipc.shutdown_agent()
        .await
        .expect("ShutdownAgent 必须在后台退出前返回 Ok(())");

    let exit_status = tokio::time::timeout(Duration::from_secs(5), spawned.exit_rx)
        .await
        .expect("等待真实 pico-agent 退出超时")
        .expect("后台回收线程通道不应提前关闭")
        .expect("wait() 应返回有效 ExitStatus");
    pid_guard.disarm();
    assert_eq!(
        exit_status.code(),
        Some(0),
        "ShutdownAgent 触发的优雅退出码必须为 0，实际={exit_status:?}"
    );

    // 等待父进程存活期间确认 /proc/<pid>/stat 已彻底回收、无 Z 态僵尸、套接字已清理、锁已释放
    wait_pid_gone_and_reaped(agent_pid, Duration::from_secs(2)).await;
    assert!(
        list_zombie_children(std::process::id()).is_empty(),
        "父进程存活期间绝不得产生任何 Z 态僵尸子进程"
    );
    assert!(!paths.gui_socket().exists());
    assert!(!paths.openxr_socket().exists());
    assert!(
        !state_paths.openxr_socket().exists(),
        "停服时必须同步清理 $XDG_STATE_HOME/pico-rs/openxr.sock"
    );
    let _reacquired =
        SingleInstanceLock::acquire(&paths.agent_lock()).expect("退出后应释放 agent.lock");

    ipc.detach(Some(Duration::from_millis(200))).await;
}

// =============================================================================
// 4. 关窗/退出存活测试：真实短期宿主子进程拉起 pico-agent 并彻底退出后，pico-agent 仍独立常驻
// =============================================================================

#[test]
#[ignore = "由 real_host_exit_keeps_detached_pico_agent_alive_and_accepting_clients 作为短期宿主子进程调用"]
fn _helper_short_lived_host_launch_agent_and_exit() {
    let runtime_dir = PathBuf::from(std::env::var_os("PICO_TEST_HELPER_RUNTIME_DIR").unwrap());
    let pid_file = PathBuf::from(std::env::var_os("PICO_TEST_HELPER_PID_FILE").unwrap());
    let paths = RuntimePaths::from_dir(runtime_dir);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async move {
        let mut cfg = ControlClientConfig::new(paths.gui_socket());
        cfg.initial_backoff = Duration::from_millis(30);
        let (ipc, _log_rx) = ControlIpcClient::spawn(cfg);

        // 通过 PICO_RS_AGENT_BIN 环境变量解析并拉起真实独立常驻 pico-agent
        let outcome = launch_agent_and_wait(&paths, &ipc, Duration::from_secs(8))
            .await
            .expect("短期宿主子进程内拉起 pico-agent 必须成功并连上 gui.sock");
        let pid = match outcome {
            LaunchAgentOutcome::Started { pid } => pid,
            LaunchAgentOutcome::AlreadyOnline => panic!("隔离目录内不应预先在线"),
        };
        assert!(ipc.link_status().is_connected());
        fs::write(&pid_file, pid.to_string()).unwrap();

        ipc.detach(Some(Duration::from_millis(250))).await;
    });
}

#[tokio::test]
async fn real_host_exit_keeps_detached_pico_agent_alive_and_accepting_clients() {
    let _serial = ENV_AND_PROC_LOCK.lock().await;
    let agent_bin = locate_or_build_agent_binary();
    let test_exe = std::env::current_exe().unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let runtime_dir = tmp.path().join("pico-rs");
    let config_home = tmp.path().join("config");
    let pid_file = tmp.path().join("agent.pid");
    fs::create_dir_all(&config_home).unwrap();

    // 启动真实短期宿主子进程，调用 pico-gui 启动逻辑拉起 pico-agent，连上后立即退出该宿主子进程
    let host_status = Command::new(&test_exe)
        .args([
            "--exact",
            "_helper_short_lived_host_launch_agent_and_exit",
            "--ignored",
            "--nocapture",
        ])
        .env(ENV_AGENT_BIN, &agent_bin)
        .env(ENV_RUNTIME_DIR, &runtime_dir)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_STATE_HOME", tmp.path().join("state"))
        .env_remove("PICO_RS_STATE_DIR")
        .env("PICO_RS_LOG_DIR", tmp.path().join("logs"))
        .env("PICO_STEAMVR_OPENXR_MANIFEST", "")
        .env("PICO_XRIZER_PATH", "")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}/no-bus", tmp.path().display()),
        )
        .env("PICO_TEST_HELPER_RUNTIME_DIR", &runtime_dir)
        .env("PICO_TEST_HELPER_PID_FILE", &pid_file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .status()
        .expect("启动短期宿主子进程失败");
    assert!(
        host_status.success(),
        "短期宿主子进程必须正常退出，实际={host_status:?}"
    );

    let agent_pid: u32 = fs::read_to_string(&pid_file)
        .expect("短期宿主应写入拉起的 pico-agent PID")
        .trim()
        .parse()
        .unwrap();
    let mut pid_guard = DetachedPidGuard::new(agent_pid);

    // 宿主进程已彻底退出，等待短暂窗口确认 pico-agent 仍在独立常驻运行
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        is_pid_alive_non_zombie(agent_pid),
        "短期宿主子进程退出后，pico-agent ({agent_pid}) 必须保持存活且非僵尸"
    );

    // 验证独立会话/进程组（SID == PGID == agent_pid）
    // SAFETY: `getsid` / `getpgid` 仅查询目标 PID 的会话与进程组号。
    let sid = unsafe { libc::getsid(agent_pid as libc::pid_t) };
    let pgid = unsafe { libc::getpgid(agent_pid as libc::pid_t) };
    assert_eq!(
        sid, agent_pid as libc::pid_t,
        "pico-agent 必须脱离至独立会话"
    );
    assert_eq!(
        pgid, agent_pid as libc::pid_t,
        "pico-agent 必须脱离至独立进程组"
    );

    // 校验 0700 目录权限与 agent.lock 单实例锁仍然有效
    let paths = RuntimePaths::from_dir(runtime_dir);
    assert_eq!(runtime_dir_permissions(&paths).unwrap(), 0o700);
    assert!(matches!(
        SingleInstanceLock::acquire(&paths.agent_lock()),
        Err(IpcError::AlreadyLocked { .. })
    ));
    assert!(paths.openxr_socket().exists(), "openxr.sock 必须持续可用");

    // 新开客户端连接 gui.sock 仍可正常握手并获取最新快照，随后经 ShutdownAgent 优雅停止
    let mut cfg = ControlClientConfig::new(paths.gui_socket());
    cfg.initial_backoff = Duration::from_millis(30);
    let (ipc2, _log_rx2) = ControlIpcClient::spawn(cfg);
    let mut link_rx2 = ipc2.link_receiver();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if link_rx2.borrow().is_connected() {
                return;
            }
            link_rx2.changed().await.unwrap();
        }
    })
    .await
    .expect("宿主退出后，新开的 GUI 客户端必须能继续连上独立常驻的 pico-agent");
    assert!(ipc2.latest_state().state.manual_detect_endpoint.is_some());

    ipc2.shutdown_agent()
        .await
        .expect("新客户端发送 ShutdownAgent 必须收到 Ok(())");
    wait_pid_gone_and_reaped(agent_pid, Duration::from_secs(5)).await;
    pid_guard.disarm();
    assert!(!paths.gui_socket().exists());
    assert!(!paths.openxr_socket().exists());
    let state_paths = RuntimePaths::from_dir(tmp.path().join("state").join("pico-rs"));
    assert!(
        !state_paths.openxr_socket().exists(),
        "停服时必须同步清理 $XDG_STATE_HOME/pico-rs/openxr.sock"
    );
    let _lock = SingleInstanceLock::acquire(&paths.agent_lock()).expect("停止后锁应释放");
    ipc2.detach(Some(Duration::from_millis(200))).await;
}

// =============================================================================
// 5. 防多实例竞争、失败路径（缺失/无权限/启动即退出）与零僵尸验证
// =============================================================================

#[tokio::test]
async fn concurrent_launches_enforce_single_instance_and_failure_paths_leave_zero_zombies() {
    let _serial = ENV_AND_PROC_LOCK.lock().await;
    let agent_bin = locate_or_build_agent_binary();
    let tmp = tempfile::tempdir().unwrap();
    let runtime_dir = tmp.path().join("pico-rs");
    let config_home = tmp.path().join("config");
    fs::create_dir_all(&config_home).unwrap();

    let _env_guard = EnvRestoreGuard::set_isolated(&config_home, tmp.path());

    let paths = RuntimePaths::from_dir(runtime_dir);
    let mut cfg = ControlClientConfig::new(paths.gui_socket());
    cfg.initial_backoff = Duration::from_millis(30);
    cfg.max_backoff = Duration::from_millis(120);
    let (ipc, _log_rx) = ControlIpcClient::spawn(cfg);

    // (a) 异常路径 1：启动即以非零退出码退出的假脚本 -> 明确报错且无僵尸
    let fail_exit_script = tmp.path().join("fake-agent-exit-17.sh");
    write_exec_script(&fail_exit_script, "#!/bin/sh\nexit 17\n", 0o755);
    let err_17 =
        launch_resolved_agent_and_wait(&fail_exit_script, &paths, &ipc, Duration::from_secs(3))
            .await
            .unwrap_err();
    assert_eq!(
        err_17,
        AgentLaunchError::ExitedEarly {
            code: Some(17),
            signal: None
        }
    );
    assert!(err_17.user_message().contains("退出码 17"));

    // (b) 异常路径 2：启动即以退出码 0 退出且不监听 gui.sock 的假脚本 -> 明确报错且无僵尸
    let zero_exit_script = tmp.path().join("fake-agent-exit-0.sh");
    write_exec_script(&zero_exit_script, "#!/bin/sh\nexit 0\n", 0o755);
    let err_0 =
        launch_resolved_agent_and_wait(&zero_exit_script, &paths, &ipc, Duration::from_secs(3))
            .await
            .unwrap_err();
    assert_eq!(
        err_0,
        AgentLaunchError::ExitedEarly {
            code: Some(0),
            signal: None
        }
    );
    assert!(err_0.user_message().contains("退出码 0"));

    // (c) 异常路径 3：无执行权限文件 -> SpawnFailed/PermissionDenied 且无僵尸
    let non_exec_file = tmp.path().join("fake-agent-no-exec.sh");
    write_exec_script(&non_exec_file, "#!/bin/sh\nexit 0\n", 0o644);
    let err_perm =
        launch_resolved_agent_and_wait(&non_exec_file, &paths, &ipc, Duration::from_secs(2))
            .await
            .unwrap_err();
    assert!(matches!(err_perm, AgentLaunchError::SpawnFailed { .. }));
    assert!(err_perm.user_message().contains("权限"));

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        list_zombie_children(std::process::id()).is_empty(),
        "异常脚本启动失败后绝不能残留僵尸进程"
    );

    // (d) 并发 4 次同时触发真实 pico-agent 启动：只保留 1 个存活实例，全部调用均以建连成功收敛，零僵尸
    let (r1, r2, r3, r4) = tokio::join!(
        launch_resolved_agent_and_wait(&agent_bin, &paths, &ipc, Duration::from_secs(8)),
        launch_resolved_agent_and_wait(&agent_bin, &paths, &ipc, Duration::from_secs(8)),
        launch_resolved_agent_and_wait(&agent_bin, &paths, &ipc, Duration::from_secs(8)),
        launch_resolved_agent_and_wait(&agent_bin, &paths, &ipc, Duration::from_secs(8)),
    );
    let mut spawned_pids = Vec::new();
    for res in [r1, r2, r3, r4] {
        match res.expect("并发拉起时单实例竞争退出不应导致调用卡在报错态") {
            LaunchAgentOutcome::Started { pid } => spawned_pids.push(pid),
            LaunchAgentOutcome::AlreadyOnline => {}
        }
    }
    assert!(!spawned_pids.is_empty());

    // 等待竞争败者完成退出并被后台回收线程收割
    tokio::time::sleep(Duration::from_millis(250)).await;
    let alive_pids: Vec<u32> = spawned_pids
        .iter()
        .copied()
        .filter(|&pid| is_pid_alive_non_zombie(pid))
        .collect();
    assert_eq!(
        alive_pids.len(),
        1,
        "并发触发启动绝不能产生第二个 pico-agent 实例，实际存活={alive_pids:?}"
    );
    let winner_pid = alive_pids[0];
    let mut winner_guard = DetachedPidGuard::new(winner_pid);

    for &pid in &spawned_pids {
        if pid != winner_pid {
            assert_ne!(
                proc_state(pid),
                Some('Z'),
                "竞争退出的 pico-agent 子进程 {pid} 不得成为僵尸进程"
            );
        }
    }
    assert!(
        list_zombie_children(std::process::id()).is_empty(),
        "并发拉起并回收后父进程下绝不得有 Z 态僵尸子进程"
    );

    // 优雅停止唯一存活实例，验证彻底退出与零僵尸
    ipc.shutdown_agent().await.unwrap();
    wait_pid_gone_and_reaped(winner_pid, Duration::from_secs(5)).await;
    winner_guard.disarm();
    assert!(
        list_zombie_children(std::process::id()).is_empty(),
        "停止后父进程存活期间绝不得有 Z 态僵尸子进程"
    );

    ipc.detach(Some(Duration::from_millis(200))).await;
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

#[tokio::test]
async fn spawn_detached_agent_strips_oneshot_gui_test_env_vars() {
    let _serial = ENV_AND_PROC_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let runtime_dir = tmp.path().join("pico-rs");
    let config_home = tmp.path().join("config");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::create_dir_all(&config_home).unwrap();
    let dump_file = tmp.path().join("child_env.txt");

    let _env_guard = EnvRestoreGuard::set_isolated(&config_home, tmp.path());

    let gui_test_vars = [
        ("PICO_GUI_SMOKE_EXIT_MS", "500"),
        ("PICO_GUI_INITIAL_PAGE", "tracking"),
        ("PICO_GUI_WINDOW_WIDTH", "1520"),
        ("PICO_GUI_WINDOW_HEIGHT", "880"),
    ];
    struct GuiTestEnvGuard(Vec<(&'static str, Option<OsString>)>);
    impl Drop for GuiTestEnvGuard {
        fn drop(&mut self) {
            // SAFETY: 受 `ENV_AND_PROC_LOCK` 互斥保护，恢复测试前环境变量。
            unsafe {
                for (k, prev) in &self.0 {
                    match prev {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
    }
    let saved: Vec<_> = gui_test_vars
        .iter()
        .map(|(k, _)| (*k, std::env::var_os(k)))
        .collect();
    // SAFETY: 受 `ENV_AND_PROC_LOCK` 互斥保护，退出前由 `GuiTestEnvGuard` 恢复。
    unsafe {
        for (k, v) in gui_test_vars {
            std::env::set_var(k, v);
        }
    }
    let _gui_env_guard = GuiTestEnvGuard(saved);

    let script = tmp.path().join("dump-env-agent.sh");
    write_exec_script(
        &script,
        &format!(
            "#!/bin/sh\n\
             printf 'SMOKE=%s\\nPAGE=%s\\nWIDTH=%s\\nHEIGHT=%s\\nRUNTIME=%s\\n' \
             \"${{PICO_GUI_SMOKE_EXIT_MS-<unset>}}\" \
             \"${{PICO_GUI_INITIAL_PAGE-<unset>}}\" \
             \"${{PICO_GUI_WINDOW_WIDTH-<unset>}}\" \
             \"${{PICO_GUI_WINDOW_HEIGHT-<unset>}}\" \
             \"${{PICO_RS_RUNTIME_DIR-<unset>}}\" > \"{}\"\n",
            dump_file.display()
        ),
        0o755,
    );

    let paths = RuntimePaths::from_dir(runtime_dir.clone());
    let spawned = spawn_detached_agent(&script, &paths).unwrap();
    let status = tokio::time::timeout(Duration::from_secs(3), spawned.exit_rx)
        .await
        .expect("等待子脚本退出超时")
        .unwrap()
        .unwrap();
    assert!(status.success());

    let dumped = fs::read_to_string(&dump_file).unwrap();
    assert!(
        dumped.contains("SMOKE=<unset>\n"),
        "应剥离 PICO_GUI_SMOKE_EXIT_MS，实际:\n{dumped}"
    );
    assert!(
        dumped.contains("PAGE=<unset>\n"),
        "应剥离 PICO_GUI_INITIAL_PAGE，实际:\n{dumped}"
    );
    assert!(
        dumped.contains("WIDTH=<unset>\n"),
        "应剥离 PICO_GUI_WINDOW_WIDTH，实际:\n{dumped}"
    );
    assert!(
        dumped.contains("HEIGHT=<unset>\n"),
        "应剥离 PICO_GUI_WINDOW_HEIGHT，实际:\n{dumped}"
    );
    assert!(
        dumped.contains(&format!("RUNTIME={}\n", runtime_dir.display())),
        "应保留并传递 PICO_RS_RUNTIME_DIR，实际:\n{dumped}"
    );
}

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
