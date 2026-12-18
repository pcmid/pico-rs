use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime};

use pico_gui::ipc_client::{ControlClientConfig, ControlIpcClient, ControlLinkStatus};
use pico_gui::state::{
    HostCapabilityGates, LogSubscriptionController, NavPage, SettingsFormState, SystemDiagSubTab,
    compute_disconnect_control_for_locale,
};
use pico_ipc::control::{
    AudioOutputMode, ColorMode, ControlClientMessage, DiagnosticLogLevel, FaceTrackingPreset,
    OpenXrRuntimeChoice, UiLanguagePreference, UiLocale, VrCodecPreference, VrResolutionPreset,
    VstChromaKey, encode_control_frame,
};
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, RuntimePaths};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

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

fn collect_matching(
    exe: &Path,
    exact: &str,
    matcher: fn(&Path) -> bool,
) -> Vec<(SystemTime, PathBuf)> {
    let mut out = Vec::new();
    let mut roots: Vec<PathBuf> = exe.ancestors().skip(1).map(Path::to_path_buf).collect();
    if let Some(tdir) = infer_target_dir_from_exe(exe) {
        roots.push(tdir.join("debug"));
        roots.push(tdir.join("release"));
    }
    for root in roots {
        let p = root.join(exact);
        if matcher(&p) {
            let canon = fs::canonicalize(&p).unwrap_or(p);
            if !out.iter().any(|(_, e)| e == &canon) {
                let mtime = fs::metadata(&canon)
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                out.push((mtime, canon));
            }
        }
    }
    out
}

fn locate_or_build_binary(pkg: &str, bin: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let matcher: fn(&Path) -> bool = |p| p.is_file();
    let mut cands = collect_matching(&exe, bin, matcher);
    if cands.is_empty() {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args(["build", "-p", pkg, "--bin", bin, "--locked"]);
        if std::env::var_os("CARGO_TARGET_DIR").is_none()
            && let Some(tdir) = infer_target_dir_from_exe(&exe)
        {
            cmd.arg("--target-dir").arg(tdir);
        }
        let status = cmd.status().unwrap();
        assert!(status.success(), "构建 {pkg}/{bin} 失败");
        cands = collect_matching(&exe, bin, matcher);
    }
    cands
        .into_iter()
        .max_by(|(t1, p1), (t2, p2)| t1.cmp(t2).then_with(|| p1.cmp(p2)))
        .map(|(_, p)| p)
        .expect("未找到构建产物")
}

fn locate_or_build_cdylib() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let matcher: fn(&Path) -> bool = |p| p.is_file();
    let mut cands = collect_matching(&exe, "libopenxr_pico.so", matcher);
    if cands.is_empty() {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args(["build", "-p", "pico-openxr", "--lib", "--locked"]);
        if std::env::var_os("CARGO_TARGET_DIR").is_none()
            && let Some(tdir) = infer_target_dir_from_exe(&exe)
        {
            cmd.arg("--target-dir").arg(tdir);
        }
        let status = cmd.status().unwrap();
        assert!(status.success(), "构建 pico-openxr cdylib 失败");
        cands = collect_matching(&exe, "libopenxr_pico.so", matcher);
    }
    cands
        .into_iter()
        .max_by(|(t1, p1), (t2, p2)| t1.cmp(t2).then_with(|| p1.cmp(p2)))
        .map(|(_, p)| p)
        .expect("未找到 libopenxr_pico.so")
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

async fn wait_connected(link_rx: &mut tokio::sync::watch::Receiver<ControlLinkStatus>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if link_rx.borrow().is_connected() {
                return;
            }
            link_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("等待真实 ControlIpcClient 连上真实 pico-agent 进程超时");
}

#[tokio::test]
async fn real_pico_gui_control_client_and_state_against_real_pico_agent_process() {
    let agent_bin = locate_or_build_binary("pico-agent", "pico-agent");
    let openxr_so = locate_or_build_cdylib();

    let tmp = tempfile::tempdir().unwrap();
    let runtime_dir = tmp.path().join("pico-rs");
    let config_home = tmp.path().join("config");
    let state_home = tmp.path().join("state");
    let log_dir = tmp.path().join("logs");
    let active_rt_path = config_home.join("openxr/1/active_runtime.json");
    fs::create_dir_all(active_rt_path.parent().unwrap()).unwrap();
    let original_active =
        br#"{"file_format_version":"1.0.0","runtime":{"library_path":"/opt/prev_runtime.so"}}"#;
    fs::write(&active_rt_path, original_active).unwrap();

    // 使用隔离 PICO_RS_RUNTIME_DIR / XDG_CONFIG_HOME / XDG_STATE_HOME / PICO_RS_LOG_DIR 启动真实 pico-agent
    // 守护进程（禁 D-Bus 托盘与宿主 SteamVR/xrizer 自动探测，防止触碰宿主机真实配置与状态目录）
    let child = Command::new(&agent_bin)
        .env(ENV_RUNTIME_DIR, &runtime_dir)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_STATE_HOME", &state_home)
        .env_remove("PICO_RS_STATE_DIR")
        .env("PICO_RS_LOG_DIR", &log_dir)
        .env("PICO_OPENXR_LIBRARY_PATH", &openxr_so)
        .env("PICO_STEAMVR_OPENXR_MANIFEST", "")
        .env("PICO_XRIZER_PATH", "")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}/no-bus", tmp.path().display()),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("启动真实 pico-agent 二进制失败");
    let mut agent_proc = ChildGuard(child);

    let paths = RuntimePaths::from_dir(runtime_dir.clone());
    tokio::time::timeout(Duration::from_secs(5), async {
        while !paths.gui_socket().exists() || !paths.openxr_socket().exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("真实 pico-agent 进程必须在隔离运行时目录中创建 gui.sock 与 openxr.sock");

    // 启动真实 pico-gui 的 ControlIpcClient 连接真实 pico-agent 进程
    let mut cfg = ControlClientConfig::new(paths.gui_socket());
    cfg.initial_backoff = Duration::from_millis(30);
    let (handle, mut log_rx) = ControlIpcClient::spawn(cfg.clone());
    let mut link_rx = handle.link_receiver();
    wait_connected(&mut link_rx).await;

    // 回归校验 P1-1（默认 Warn 订阅）：不调用任何测试日志注入命令，向真实 pico-agent gui.sock 发送非法首包
    // 触发真实进程内 tracing::warn!，断言实时经 DiagnosticForwardLayer 送达 ControlIpcClient
    {
        let mut rogue = UnixStream::connect(paths.gui_socket()).await.unwrap();
        let bad_first = encode_control_frame(&ControlClientMessage::Detach).unwrap();
        rogue.write_all(&bad_first).await.unwrap();
        rogue.flush().await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let batch = log_rx.recv().await.expect("诊断日志通道不应提前关闭");
            for entry in &batch.entries {
                assert!(
                    DiagnosticLogLevel::Warn.allows(entry.level),
                    "默认 Warn 订阅下绝不应收到更低级别日志: {entry:?}"
                );
                assert!(
                    !pico_ipc::control::contains_cjk(&entry.message),
                    "runtime diagnostic log must be English without CJK characters: {entry:?}"
                );
                if entry.level == DiagnosticLogLevel::Warn
                    && entry.message.contains("first frame is not Handshake")
                {
                    return;
                }
            }
        }
    })
    .await
    .expect("默认 Warn 订阅必须实时收到真实 pico-agent 进程经 tracing 打出的 Warn 日志");

    let initial = handle.latest_state();
    assert!(initial.state.manual_detect_endpoint.is_some());
    assert!(!initial.state.openxr_runtime.is_pico_active);

    // 验证前端能力门控与断开按钮控制与真实后台状态一致
    let _gates = HostCapabilityGates::from_capabilities_for_locale(
        &initial.state.host_capabilities,
        UiLocale::ZhCn,
    );
    let disc_ctrl = compute_disconnect_control_for_locale(
        &handle.link_status(),
        &initial.state,
        UiLocale::ZhCn,
    );
    assert!(!disc_ctrl.enabled);

    // 使用真实 pico-gui SettingsFormState 即改即发接口编辑串流设置 + 无损三字段 + 连接策略，并经 ControlIpcClient 提交给真实 pico-agent
    let mut form = SettingsFormState::from_daemon_state(&initial.state);
    form.set_desktop_sharpen_pct(72).unwrap();
    form.set_desktop_mipmap_bias(-1.2).unwrap();
    form.set_game_sharpen_pct(58).unwrap();
    form.set_game_gamma_ui(1.08, false).unwrap();
    form.set_controller_sensitivity_pct(68).unwrap();
    let streaming_cmd = form
        .apply_streaming_immediate(|s| {
            s.desktop_clipboard = true;
            s.game_performance_panel = true;
            s.game_asw = true;
            s.game_super_resolution = true;
            s.game_color_mode = ColorMode::Hsv14;
            s.developer_mode = false;
            s.alpha_enabled = true;
            s.depth_enabled = true;
            s.vst_chroma_key = Some(VstChromaKey {
                enabled: true,
                ..VstChromaKey::default()
            });
            s.game_hand_tracking = true;
            s.game_face_tracking = FaceTrackingPreset::HybridFtLipsync;
            s.set_game_resolution_and_clamp(VrResolutionPreset::Hd);
            s.set_active_game_bitrate_mbps(120);
            s.set_game_codec_and_clamp(VrCodecPreference::Hevc);
            s.game_frame_buffer = false;
            s.game_auto_bitrate = false;
            s.audio_desktop_spatial_enabled = false;
            s.audio_mic_enabled = false;
            s.audio_output = AudioOutputMode::Hmd;
        })
        .unwrap()
        .expect("修改串流设置应产出 UpdateStreamingSettings 命令");
    let policy_cmd = form
        .apply_policy_immediate(|p| {
            p.confirm_wireless_connect = true;
            p.auto_connect = true;
            p.auto_km_reverse_control = true;
        })
        .expect("修改连接策略应产出 UpdateConnectPolicy 命令");

    handle.send_command(streaming_cmd).await.unwrap();
    handle.send_command(policy_cmd).await.unwrap();
    handle.set_system_openxr_runtime(true).await.unwrap();
    handle
        .set_ui_language(UiLanguagePreference::En)
        .await
        .unwrap();

    // 等待真实 pico-agent 广播最新 DaemonStateView 并核对落盘持久化文件与 OpenXR 激活指向真实 libopenxr_pico.so
    let mut state_rx = handle.state_receiver();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let st = state_rx.borrow().state.clone();
            if st.streaming_settings.desktop_sharpen_pct == 72
                && st.streaming_settings.game_sharpen_pct == 58
                && !st.streaming_settings.developer_mode
                && st.streaming_settings.alpha_enabled
                && st.streaming_settings.depth_enabled
                && st.connect_policy.auto_connect
                && st.openxr_runtime.is_pico_active
                && st.openxr_runtime.preferred_runtime == Some(OpenXrRuntimeChoice::OpenXr)
                && st.ui_language == UiLanguagePreference::En
            {
                break;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .expect(
        "真实 pico-agent 必须同步串流设置、无损三字段、单一状态源语言与 OpenXR 激活状态回 pico-gui",
    );

    let persisted_cfg_path = config_home.join("pico-rs/agent_config.json");
    assert!(persisted_cfg_path.is_file());
    let active_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&active_rt_path).unwrap()).unwrap();
    assert_eq!(
        active_json["runtime"]["library_path"].as_str(),
        Some(openxr_so.to_string_lossy().as_ref())
    );

    // 验证通过真实 ControlIpcClient 回滚系统 OpenXR runtime，并同步更新 openxr_preferred_runtime 与落盘配置
    handle.set_system_openxr_runtime(false).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let st = state_rx.borrow().state.clone();
            if !st.openxr_runtime.is_pico_active
                && st.openxr_runtime.preferred_runtime == Some(OpenXrRuntimeChoice::SteamXr)
            {
                break;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(fs::read(&active_rt_path).unwrap(), original_active);
    let persisted_after_rollback: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&persisted_cfg_path).unwrap()).unwrap();
    assert_eq!(
        persisted_after_rollback["openxr_preferred_runtime"].as_str(),
        Some("steamxr")
    );
    assert_eq!(persisted_after_rollback["ui_language"].as_str(), Some("en"));

    // 验证通过 SetSystemOpenXrRuntime(true) 激活后同样同步 preferred_runtime=OpenXr 与落盘配置，随后再回滚恢复
    handle.set_system_openxr_runtime(true).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let st = state_rx.borrow().state.clone();
            if st.openxr_runtime.is_pico_active
                && st.openxr_runtime.preferred_runtime == Some(OpenXrRuntimeChoice::OpenXr)
            {
                break;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let persisted_after_reactivate: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&persisted_cfg_path).unwrap()).unwrap();
    assert_eq!(
        persisted_after_reactivate["openxr_preferred_runtime"].as_str(),
        Some("openxr")
    );

    handle.set_system_openxr_runtime(false).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let st = state_rx.borrow().state.clone();
            if !st.openxr_runtime.is_pico_active
                && st.openxr_runtime.preferred_runtime == Some(OpenXrRuntimeChoice::SteamXr)
            {
                break;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(fs::read(&active_rt_path).unwrap(), original_active);

    // 验证真实 LogSubscriptionController 在方案 B（系统与诊断 -> 诊断日志）下动态提级至 Trace 后实时收到真实 pico-agent 进程的 Trace 日志，
    // 并在离开诊断日志视图后恢复 Warn
    let mut log_sub = LogSubscriptionController::default();
    assert_eq!(log_sub.switch_page(NavPage::SystemDiag), None);
    assert_eq!(
        log_sub.switch_diag_sub_tab(SystemDiagSubTab::DiagnosticLogs),
        None
    );
    let trace_lvl = log_sub.select_log_level(DiagnosticLogLevel::Trace).unwrap();
    handle.set_log_level(trace_lvl).await.unwrap();

    // 触发真实 pico-agent 刷新状态快照（产生真实 tracing::trace! 日志）
    handle
        .send_command(pico_ipc::control::ControlCommand::UpdateConnectPolicy {
            confirm_wireless_connect: true,
            auto_connect: true,
            auto_km_reverse_control: false,
        })
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let batch = log_rx.recv().await.expect("诊断日志通道不应提前关闭");
            if batch.entries.iter().any(|e| {
                e.level == DiagnosticLogLevel::Trace && e.message.contains("DaemonStateView")
            }) {
                return;
            }
        }
    })
    .await
    .expect("切至 Trace 后必须实时收到真实 pico-agent 进程经 tracing 打出的 Trace 日志");

    let warn_lvl = log_sub.switch_page(NavPage::Device).unwrap();
    assert_eq!(warn_lvl, DiagnosticLogLevel::Warn);
    handle.set_log_level(warn_lvl).await.unwrap();

    // 验证 Detach 断开后真实 pico-agent 依然存活且接受二次重连读到完整持久化配置
    handle.detach(Some(Duration::from_millis(250))).await;
    assert!(
        agent_proc.0.try_wait().unwrap().is_none(),
        "GUI 发送 Detach 后真实 pico-agent 守护进程必须保持存活"
    );

    let (handle2, _log_rx2) = ControlIpcClient::spawn(cfg);
    let mut link_rx2 = handle2.link_receiver();
    wait_connected(&mut link_rx2).await;
    let reconnected = handle2.latest_state();
    assert_eq!(reconnected.state.streaming_settings.desktop_sharpen_pct, 72);
    assert_eq!(
        reconnected.state.streaming_settings.game_resolution,
        VrResolutionPreset::Hd
    );
    assert_eq!(
        reconnected
            .state
            .streaming_settings
            .active_game_bitrate_mbps(),
        120
    );
    assert_eq!(
        reconnected.state.streaming_settings.game_codec,
        VrCodecPreference::Hevc
    );
    assert!(!reconnected.state.streaming_settings.game_frame_buffer);
    assert!(reconnected.state.streaming_settings.alpha_enabled);
    assert!(reconnected.state.streaming_settings.depth_enabled);
    assert_eq!(reconnected.state.ui_language, UiLanguagePreference::En);
    assert_eq!(
        reconnected.state.openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    handle2.detach(Some(Duration::from_millis(250))).await;

    // 发送 SIGTERM 验证真实 pico-agent 优雅退出并清理套接字
    let pid = agent_proc.0.id() as libc::pid_t;
    // SAFETY: `pid` 为本测试刚启动的子进程，发送标准 SIGTERM。
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let exit_status = tokio::task::spawn_blocking(move || agent_proc.0.wait().unwrap())
        .await
        .unwrap();
    assert!(
        exit_status.success(),
        "真实 pico-agent 收到 SIGTERM 必须以 0 正常退出，实际={exit_status:?}"
    );
    assert!(!paths.gui_socket().exists());
    assert!(!paths.openxr_socket().exists());
}
