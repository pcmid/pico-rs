use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use pico_gui::agent_launcher::{
    AgentLaunchError, ENV_AGENT_BIN, LaunchAgentOutcome, launch_agent_and_wait,
    launch_resolved_agent_and_wait, spawn_detached_agent,
};
use pico_gui::ipc_client::{ControlClientConfig, ControlIpcClient, ControlLinkStatus};
use pico_gui::lifecycle::runtime_dir_permissions;
use pico_ipc::IpcError;
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, RuntimePaths, SingleInstanceLock};

use crate::harness::{
    DetachedPidGuard, ENV_AND_PROC_LOCK, EnvRestoreGuard, is_pid_alive_non_zombie,
    list_zombie_children, locate_or_build_agent_binary, proc_state, wait_pid_gone_and_reaped,
    write_exec_script,
};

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
            "detached_process_lifecycle::_helper_short_lived_host_launch_agent_and_exit",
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
