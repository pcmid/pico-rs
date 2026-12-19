use std::fs;
use std::os::unix::fs as unix_fs;
use std::time::Duration;

use crate::harness::test_runtime_config;
use pico_agent::gui_ipc::{read_control_frame, write_control_frame};
use pico_agent::openxr_runtime::OpenXrRuntimeSwitcher;
use pico_agent::runtime::start_agent_runtime;
use pico_ipc::control::{
    ControlClientMessage, ControlCommand, ControlHandshake, ControlServerMessage,
    DiagnosticLogLevel, OpenXrRuntimeChoice,
};
use pico_ipc::version::IpcVersion;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_reconciles_unpersisted_openxr_from_disk_while_preserving_persisted_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_pico_so = tmp.path().join("libopenxr_pico.so");
    fs::write(&fake_pico_so, b"ELF-PICO").unwrap();
    let active_rt = tmp.path().join("openxr/1/active_runtime.json");
    let pico_manifest = tmp.path().join("pico-rs/openxr_pico_manifest.json");
    let cfg_file = tmp.path().join("pico-rs/agent_config.json");

    // 预先在磁盘创建已激活的 PICO OpenXR 清单与 active_runtime.json 软链，但 agent_config.json 尚未落盘
    let mut pre_switcher = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    );
    pre_switcher.set_system_openxr_runtime(true).unwrap();
    assert!(!cfg_file.exists());

    // 1) agent_config.json 未落盘时启动 pico-agent：自动按磁盘真实激活态将初始 game_runtime 对齐为 OpenXr
    let mut cfg1 = test_runtime_config(&tmp);
    cfg1.config_file_path = Some(cfg_file.clone());
    cfg1.host_capabilities_override = Some(pico_ipc::control::HostCapabilities::default());
    cfg1.shm_name = format!("pico-oxr-sync1-{}", std::process::id());
    cfg1.openxr_switcher = Some(OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    ));
    let agent1 = start_agent_runtime(cfg1).await.unwrap();
    {
        let snap = agent1.state_rx.borrow().clone();
        assert!(snap.openxr_runtime.is_pico_active);
        assert_eq!(snap.openxr_runtime.preferred_runtime, None);
        assert_eq!(
            snap.openxr_runtime.effective_active_or_preferred(),
            Some(OpenXrRuntimeChoice::OpenXr),
            "unpersisted agent_config.json with active openxr_pico_manifest.json on disk must dynamically derive Some(OpenXr)"
        );
    }
    agent1.shutdown().await;
    assert!(
        !cfg_file.exists(),
        "read-only startup reconciliation must not gratuitously create agent_config.json without user mutation"
    );

    // 2) agent_config.json 已落盘保存 preferred_runtime = Some(OpenXr)，随后外部程序删除/改写了 active_runtime.json：
    //    重启后保留用户已落盘的 OpenXr 偏好并如实上报 is_pico_active = false，供诊断卡片暴露异常不一致重写修复入口
    let mut persisted_store =
        pico_agent::daemon_core::HostConfigStore::load_or_default(cfg_file.clone()).unwrap();
    persisted_store.set_openxr_preferred_runtime(Some(OpenXrRuntimeChoice::OpenXr));
    persisted_store.save_atomic().unwrap();
    assert!(cfg_file.exists());
    fs::remove_file(&active_rt).unwrap();

    let mut cfg2 = test_runtime_config(&tmp);
    cfg2.config_file_path = Some(cfg_file.clone());
    cfg2.host_capabilities_override = Some(pico_ipc::control::HostCapabilities::default());
    cfg2.shm_name = format!("pico-oxr-sync2-{}", std::process::id());
    cfg2.openxr_switcher = Some(OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    ));
    let agent2 = start_agent_runtime(cfg2).await.unwrap();
    {
        let snap = agent2.state_rx.borrow().clone();
        assert!(!snap.openxr_runtime.is_pico_active);
        assert_eq!(
            snap.openxr_runtime.preferred_runtime,
            Some(OpenXrRuntimeChoice::OpenXr),
            "persisted preferred_runtime = Some(OpenXr) must be preserved when external program removes active_runtime.json"
        );
    }

    // 通过 gui.sock 发送 SetSystemOpenXrRuntime { activate_pico: true }（重新写入修复）后，磁盘与配置恢复一致
    let mut gui_sock = tokio::net::UnixStream::connect(agent2.runtime_paths.gui_socket())
        .await
        .unwrap();
    write_control_frame(
        &mut gui_sock,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }),
    )
    .await
    .unwrap();
    let _ack: ControlServerMessage = read_control_frame(&mut gui_sock).await.unwrap();

    write_control_frame(
        &mut gui_sock,
        &ControlClientMessage::Request {
            request_id: 77,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: true,
            },
        },
    )
    .await
    .unwrap();
    loop {
        match read_control_frame::<_, ControlServerMessage>(&mut gui_sock)
            .await
            .unwrap()
        {
            ControlServerMessage::Response {
                request_id: 77,
                result,
            } => {
                result.unwrap();
                break;
            }
            _ => continue,
        }
    }
    {
        let snap = agent2.state_rx.borrow().clone();
        assert!(snap.openxr_runtime.is_pico_active);
        assert_eq!(
            snap.openxr_runtime.preferred_runtime,
            Some(OpenXrRuntimeChoice::OpenXr)
        );
    }
    agent2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steamvr_installed_unconfigured_vs_persisted_and_live_external_disk_polling() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_pico_so = tmp.path().join("libopenxr_pico.so");
    fs::write(&fake_pico_so, b"ELF-PICO").unwrap();
    let fake_steam_so = tmp.path().join("steamvr/bin/linux64/vrclient.so");
    fs::create_dir_all(fake_steam_so.parent().unwrap()).unwrap();
    fs::write(&fake_steam_so, b"ELF-STEAMVR").unwrap();
    let steam_manifest = tmp.path().join("steamvr/steamxr_linux64.json");
    fs::write(
        &steam_manifest,
        r#"{"file_format_version":"1.0.0","runtime":{"name":"SteamVR","library_path":"./bin/linux64/vrclient.so"}}"#,
    )
    .unwrap();
    let fake_monado_so = tmp.path().join("monado/libmonado.so");
    fs::create_dir_all(fake_monado_so.parent().unwrap()).unwrap();
    fs::write(&fake_monado_so, b"ELF-MONADO").unwrap();
    let monado_manifest = tmp.path().join("monado/openxr_monado.json");
    fs::write(
        &monado_manifest,
        format!(
            r#"{{"file_format_version":"1.0.0","runtime":{{"name":"Monado","library_path":"{}"}}}}"#,
            fake_monado_so.display()
        ),
    )
    .unwrap();

    let active_rt = tmp.path().join("openxr/1/active_runtime.json");
    let pico_manifest = tmp.path().join("pico-rs/openxr_pico_manifest.json");
    let cfg_file = tmp.path().join("pico-rs/agent_config.json");

    // 1) 旧版 agent_config.json 兼容推断：不含 openxr_preferred_runtime 字段时，
    //    - 未显式配置且默认 SteamXr -> None；
    //    - 旧 openxr_runtime_configured == true 且 SteamXr -> Some(SteamXr)；
    //    - 旧 streaming.game_runtime == "openxr" -> Some(OpenXr)。
    {
        let mut legacy = pico_agent::daemon_core::HostConfigStore::default();
        legacy.set_config_path(Some(cfg_file.clone()));
        legacy.save_atomic().unwrap();
        let mut raw_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg_file).unwrap()).unwrap();
        raw_json
            .as_object_mut()
            .unwrap()
            .remove("openxr_preferred_runtime");
        raw_json["streaming"]["game_runtime"] = serde_json::Value::String("steamxr".to_owned());
        fs::write(&cfg_file, serde_json::to_vec_pretty(&raw_json).unwrap()).unwrap();

        let loaded_default =
            pico_agent::daemon_core::HostConfigStore::load_or_default(cfg_file.clone()).unwrap();
        assert!(loaded_default.loaded_from_disk());
        assert_eq!(
            loaded_default.openxr_preferred_runtime(),
            None,
            "legacy agent_config.json with default SteamXr must remain None"
        );

        raw_json["openxr_runtime_configured"] = serde_json::Value::Bool(true);
        fs::write(&cfg_file, serde_json::to_vec_pretty(&raw_json).unwrap()).unwrap();
        let loaded_steam =
            pico_agent::daemon_core::HostConfigStore::load_or_default(cfg_file.clone()).unwrap();
        assert_eq!(
            loaded_steam.openxr_preferred_runtime(),
            Some(OpenXrRuntimeChoice::SteamXr)
        );

        raw_json
            .as_object_mut()
            .unwrap()
            .remove("openxr_runtime_configured");
        raw_json["streaming"]["game_runtime"] = serde_json::Value::String("openxr".to_owned());
        fs::write(&cfg_file, serde_json::to_vec_pretty(&raw_json).unwrap()).unwrap();
        let loaded_pico =
            pico_agent::daemon_core::HostConfigStore::load_or_default(cfg_file.clone()).unwrap();
        assert_eq!(
            loaded_pico.openxr_preferred_runtime(),
            Some(OpenXrRuntimeChoice::OpenXr)
        );
        fs::remove_file(&cfg_file).unwrap();
    }

    // 2) 本机已安装 SteamVR（can_rollback == true），但初始 active_runtime.json 指向第三方 Monado：
    //    仅修改语言/连接策略/画质落盘不会把 is_runtime_configured 置为 true；
    //    随后发送 SetSystemOpenXrRuntime { activate_pico: false } 可写入指向 SteamVR 并置 is_runtime_configured = true
    fs::create_dir_all(active_rt.parent().unwrap()).unwrap();
    unix_fs::symlink(&monado_manifest, &active_rt).unwrap();

    let mut cfg = test_runtime_config(&tmp);
    cfg.config_file_path = Some(cfg_file.clone());
    cfg.host_capabilities_override = Some(pico_ipc::control::HostCapabilities::default());
    cfg.shm_name = format!("pico-oxr-live-poll-{}", std::process::id());
    cfg.clipboard_poll_interval = Duration::from_millis(35);
    cfg.openxr_switcher = Some(
        OpenXrRuntimeSwitcher::new(
            active_rt.clone(),
            pico_manifest.clone(),
            fake_pico_so.clone(),
        )
        .with_steamvr_manifest(Some(steam_manifest.clone())),
    );
    let agent = start_agent_runtime(cfg).await.unwrap();

    let mut gui_sock = tokio::net::UnixStream::connect(agent.runtime_paths.gui_socket())
        .await
        .unwrap();
    write_control_frame(
        &mut gui_sock,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }),
    )
    .await
    .unwrap();
    let ack = match read_control_frame::<_, ControlServerMessage>(&mut gui_sock)
        .await
        .unwrap()
    {
        ControlServerMessage::HandshakeAck(ack) => ack,
        other => panic!("expected HandshakeAck, got {other:?}"),
    };
    assert!(ack.initial_state.openxr_runtime.can_rollback);
    assert!(!ack.initial_state.openxr_runtime.is_pico_active);
    assert!(
        !ack.initial_state.openxr_runtime.is_steamvr_active,
        "3rd-party Monado manifest must not be reported as SteamVR active"
    );
    assert_eq!(ack.initial_state.openxr_runtime.preferred_runtime, None);

    async fn send_req_and_wait_snap(
        gui_sock: &mut tokio::net::UnixStream,
        req_id: u64,
        command: ControlCommand,
    ) -> pico_ipc::control::DaemonStateView {
        let req = ControlClientMessage::Request {
            request_id: req_id,
            command,
        };
        write_control_frame(gui_sock, &req).await.unwrap();
        let mut latest_snap = None;
        let mut got_resp = false;
        while !(got_resp && latest_snap.is_some()) {
            match read_control_frame::<_, ControlServerMessage>(gui_sock)
                .await
                .unwrap()
            {
                ControlServerMessage::Response { request_id, result } if request_id == req_id => {
                    result.unwrap();
                    got_resp = true;
                }
                ControlServerMessage::StateSnapshot(snap) => {
                    latest_snap = Some(*snap);
                }
                _ => {}
            }
        }
        latest_snap.unwrap()
    }

    // 仅修改 UI 语言与非运行时画质参数落盘：preferred_runtime 仍为 None
    let snap_after_lang = send_req_and_wait_snap(
        &mut gui_sock,
        1,
        ControlCommand::SetUiLanguage(pico_ipc::control::UiLanguagePreference::En),
    )
    .await;
    assert_eq!(snap_after_lang.openxr_runtime.preferred_runtime, None);
    let mut updated_streaming = snap_after_lang.streaming_settings.clone();
    updated_streaming.game_sharpen_pct = 45;
    let snap_after_sharpen = send_req_and_wait_snap(
        &mut gui_sock,
        2,
        ControlCommand::UpdateStreamingSettings(updated_streaming),
    )
    .await;
    assert!(cfg_file.exists());
    assert_eq!(
        snap_after_sharpen.openxr_runtime.preferred_runtime, None,
        "saving unrelated language or streaming settings must keep preferred_runtime == None"
    );

    // 用户显式选择 SteamVR：将 active_runtime.json 写入指向 steamxr_linux64.json 并标记 preferred_runtime = Some(SteamXr)
    let snap_after_steam = send_req_and_wait_snap(
        &mut gui_sock,
        3,
        ControlCommand::SetSystemOpenXrRuntime {
            activate_pico: false,
        },
    )
    .await;
    assert!(snap_after_steam.openxr_runtime.is_steamvr_active);
    assert!(!snap_after_steam.openxr_runtime.is_pico_active);
    assert_eq!(
        snap_after_steam.openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    assert_eq!(fs::read_link(&active_rt).unwrap(), steam_manifest);

    // 无磁盘变化时等待多个轮询周期：revision 保持稳定不空转递增
    let stable_rev = agent.state_rx.borrow().revision;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        agent.state_rx.borrow().revision,
        stable_rev,
        "periodic OpenXR disk polling must not increment revision when disk state is unchanged"
    );

    // 3) 在线期间外部删除 active_runtime.json：无需任何命令触发，自动向已连接 gui.sock 推送新 StateSnapshot
    fs::remove_file(&active_rt).unwrap();
    let pushed_after_delete = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ControlServerMessage::StateSnapshot(snap) =
                read_control_frame::<_, ControlServerMessage>(&mut gui_sock)
                    .await
                    .unwrap()
                && !snap.openxr_runtime.is_steamvr_active
                && snap.openxr_runtime.active_manifest_path.is_none()
            {
                return *snap;
            }
        }
    })
    .await
    .expect(
        "external deletion of active_runtime.json must automatically push updated StateSnapshot",
    );
    assert_eq!(
        pushed_after_delete.openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::SteamXr)
    );

    // 4) 切换到 PICO XR 后，外部直接删除目标清单 openxr_pico_manifest.json 留下悬空软链：
    //    is_pico_currently_active() 立即变为 false、active_manifest_path 变为 None，并自动向 GUI 推送新快照
    let snap_pico = send_req_and_wait_snap(
        &mut gui_sock,
        4,
        ControlCommand::SetSystemOpenXrRuntime {
            activate_pico: true,
        },
    )
    .await;
    assert!(snap_pico.openxr_runtime.is_pico_active);
    assert!(pico_manifest.is_file());

    fs::remove_file(&pico_manifest).unwrap();
    assert!(
        fs::symlink_metadata(&active_rt).is_ok(),
        "dangling symlink active_runtime.json still exists on disk"
    );
    let pushed_dangling = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ControlServerMessage::StateSnapshot(snap) =
                read_control_frame::<_, ControlServerMessage>(&mut gui_sock)
                    .await
                    .unwrap()
                && !snap.openxr_runtime.is_pico_active
            {
                return *snap;
            }
        }
    })
    .await
    .expect(
        "dangling symlink after manifest deletion must automatically push updated StateSnapshot",
    );
    assert!(!pushed_dangling.openxr_runtime.is_pico_active);
    assert!(
        pushed_dangling
            .openxr_runtime
            .active_manifest_path
            .is_none(),
        "dangling symlink must not report stale target manifest path as active"
    );

    agent.shutdown().await;
}
