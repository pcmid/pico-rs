use std::fs;
use std::os::unix::fs as unix_fs;
use std::path::Path;

use pico_agent::openxr_runtime::{OpenXrRuntimeSwitcher, OpenXrSwitchError, OpenXrSwitchValidator};
use pico_ipc::control::OpenXrRuntimeChoice;

#[test]
fn openxr_xrizer_openvrpaths_auto_backup_switch_restore_and_rollback() {
    use pico_agent::openxr_runtime::{
        detect_xrizer_dir_from_candidates, is_valid_xrizer_dir, openvr_backup_path,
    };

    #[derive(Debug)]
    struct AlwaysFailValidator;
    impl OpenXrSwitchValidator for AlwaysFailValidator {
        fn validate_after_write(
            &self,
            _active_runtime_path: &Path,
            _expected_library_path: &Path,
        ) -> Result<(), OpenXrSwitchError> {
            Err(OpenXrSwitchError::Validation(
                "injected validator failure".to_owned(),
            ))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let active_rt = tmp.path().join("cfg/openxr/1/active_runtime.json");
    let pico_manifest = tmp.path().join("cfg/pico-rs/openxr_pico_manifest.json");
    let openvr_paths = tmp.path().join("cfg/openvr/openvrpaths.vrpath");
    let openvr_backup = openvr_backup_path(&openvr_paths);

    let fake_pico_so = tmp.path().join("bin/libopenxr_pico.so");
    fs::create_dir_all(fake_pico_so.parent().unwrap()).unwrap();
    fs::write(&fake_pico_so, b"ELF-PICO").unwrap();

    let steamvr_dir = tmp.path().join("steam/steamapps/common/SteamVR");
    let steamvr_so = steamvr_dir.join("bin/linux64/vrclient.so");
    fs::create_dir_all(steamvr_so.parent().unwrap()).unwrap();
    fs::write(&steamvr_so, b"ELF-STEAMVR").unwrap();
    let steam_manifest = steamvr_dir.join("steamxr_linux64.json");
    fs::write(
        &steam_manifest,
        r#"{"file_format_version":"1.0.0","runtime":{"name":"SteamVR","library_path":"./bin/linux64/vrclient.so"}}"#,
    )
    .unwrap();

    // 1) 探测 xrizer：空目录或缺少 vrclient.so 的残留目录不得被误判为有效 xrizer
    let broken_xrizer = tmp.path().join("opt/xrizer-broken");
    fs::create_dir_all(broken_xrizer.join("bin/linux64")).unwrap();
    assert!(!is_valid_xrizer_dir(&broken_xrizer));

    let valid_xrizer = tmp.path().join("opt/xrizer");
    fs::create_dir_all(valid_xrizer.join("bin/linux64")).unwrap();
    fs::write(valid_xrizer.join("bin/linux64/vrclient.so"), b"ELF-XRIZER").unwrap();
    assert!(is_valid_xrizer_dir(&valid_xrizer));
    assert_eq!(
        detect_xrizer_dir_from_candidates(&[broken_xrizer.clone(), valid_xrizer.clone()]),
        Some(valid_xrizer.clone())
    );

    // 2) 预先写入带 external_drivers/config/log 的原始 SteamVR openvrpaths.vrpath
    fs::create_dir_all(openvr_paths.parent().unwrap()).unwrap();
    let orig_vrpath_bytes = format!(
        "{{\n  \"config\": [\"/tmp/steam/config\"],\n  \"external_drivers\": [\"/usr/lib/steamvr/alvr/\"],\n  \"jsonid\": \"vrpathreg\",\n  \"log\": [\"/tmp/steam/logs\"],\n  \"runtime\": [\"{}\"],\n  \"version\": 1\n}}\n",
        steamvr_dir.display()
    )
    .into_bytes();
    fs::write(&openvr_paths, &orig_vrpath_bytes).unwrap();

    // 3) 激活 PICO XR：自动备份原始 openvrpaths.vrpath 至 .pico-rs-backup 并写入指向 xrizer
    let mut switcher = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(valid_xrizer.clone()));

    let before_view = switcher.activation_view(None, None);
    assert_eq!(
        before_view.xrizer_detected_path.as_deref(),
        Some(valid_xrizer.to_string_lossy().as_ref())
    );
    assert!(!before_view.is_xrizer_active);
    assert_eq!(
        before_view.openvr_active_runtime_path.as_deref(),
        Some(steamvr_dir.to_string_lossy().as_ref())
    );

    switcher.set_system_openxr_runtime(true).unwrap();
    assert!(switcher.is_pico_currently_active());
    assert!(switcher.is_xrizer_currently_active());
    assert!(openvr_backup.is_file());
    assert_eq!(fs::read(&openvr_backup).unwrap(), orig_vrpath_bytes);

    let parsed_vrpath: serde_json::Value =
        serde_json::from_slice(&fs::read(&openvr_paths).unwrap()).unwrap();
    assert_eq!(parsed_vrpath["version"], 1);
    assert_eq!(
        parsed_vrpath["runtime"][0].as_str(),
        Some(valid_xrizer.to_string_lossy().as_ref())
    );
    let active_view = switcher.activation_view(None, Some(OpenXrRuntimeChoice::OpenXr));
    assert!(active_view.is_pico_active);
    assert!(active_view.is_xrizer_active);
    assert_eq!(
        active_view.openvr_active_runtime_path.as_deref(),
        Some(valid_xrizer.to_string_lossy().as_ref())
    );

    // 重复激活 PICO XR 绝不能覆盖原始 .pico-rs-backup
    switcher.set_system_openxr_runtime(true).unwrap();
    assert_eq!(fs::read(&openvr_backup).unwrap(), orig_vrpath_bytes);

    // 4) 模拟 pico-agent 重启（无内存备份），切回外部 SteamVR：同步还原 active_runtime.json 与 openvrpaths.vrpath，并清理 .pico-rs-backup
    let mut restarted = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(valid_xrizer.clone()));
    assert!(restarted.is_pico_currently_active());
    assert!(restarted.is_xrizer_currently_active());

    restarted.set_system_openxr_runtime(false).unwrap();
    assert!(!restarted.is_pico_currently_active());
    assert!(restarted.is_steamvr_currently_active());
    assert!(!restarted.is_xrizer_currently_active());
    assert_eq!(fs::read(&openvr_paths).unwrap(), orig_vrpath_bytes);
    assert!(
        !openvr_backup.exists(),
        "切回外部 SteamVR 还原后应同步清理 openvrpaths.vrpath.pico-rs-backup"
    );

    // 5) 写后校验失败时：active_runtime.json、openvrpaths.vrpath 与 .pico-rs-backup 必须完整事务回滚
    let mut failing = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(valid_xrizer.clone()))
    .with_validator(Box::new(AlwaysFailValidator));
    assert!(failing.set_system_openxr_runtime(true).is_err());
    assert!(failing.is_steamvr_currently_active());
    assert_eq!(fs::read(&openvr_paths).unwrap(), orig_vrpath_bytes);
    assert!(!openvr_backup.exists());

    // 6) 原先无 openvrpaths.vrpath 时：激活 PICO XR 写入 xrizer，重启后切回外部 SteamVR 安全移除该文件
    fs::remove_file(&openvr_paths).unwrap();
    let mut fresh = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(valid_xrizer.clone()));
    fresh.set_system_openxr_runtime(true).unwrap();
    assert!(fresh.is_xrizer_currently_active());
    assert!(!openvr_backup.exists());

    let mut fresh_restarted = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(valid_xrizer));
    fresh_restarted.set_system_openxr_runtime(false).unwrap();
    assert!(
        !openvr_paths.exists(),
        "激活前原本不存在 openvrpaths.vrpath 时，切回外部 SteamVR 应安全移除指向 xrizer 的配置"
    );

    // 7) 本机未安装 xrizer（xrizer_dir = None）：不影响 PICO XR OpenXR 激活，不动原有 openvrpaths.vrpath，且诊断如实上报
    fs::write(&openvr_paths, &orig_vrpath_bytes).unwrap();
    let mut no_xrizer = OpenXrRuntimeSwitcher::new(active_rt, pico_manifest, fake_pico_so)
        .with_steamvr_manifest(Some(steam_manifest))
        .with_openvr_paths_file(Some(openvr_paths.clone()))
        .with_xrizer_dir(None);
    no_xrizer.set_system_openxr_runtime(true).unwrap();
    assert!(no_xrizer.is_pico_currently_active());
    assert!(!no_xrizer.is_xrizer_currently_active());
    assert_eq!(fs::read(&openvr_paths).unwrap(), orig_vrpath_bytes);
    assert!(!openvr_backup.exists());

    let no_xrizer_view = no_xrizer.activation_view(None, Some(OpenXrRuntimeChoice::OpenXr));
    assert!(no_xrizer_view.is_pico_active);
    assert_eq!(no_xrizer_view.xrizer_detected_path, None);
    assert!(!no_xrizer_view.is_xrizer_active);
    assert_eq!(
        no_xrizer_view.openvr_active_runtime_path.as_deref(),
        Some(steamvr_dir.to_string_lossy().as_ref())
    );
    assert!(!no_xrizer_view.has_pending_openvr_restore);
}

#[test]
fn openxr_xrizer_dynamic_redetect_migration_uninstall_and_ch1_sync() {
    use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
    use pico_agent::daemon_core::DaemonCore;
    use pico_agent::openxr_runtime::{
        ENV_XRIZER_PATH, openvr_backup_path, openvr_takeover_state_path,
    };
    use pico_agent::protocol_session::TransportInboundEvent;
    use pico_ipc::shm::TrackingShmWriter;
    use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, encode_ch1_mux_frame};
    use pico_protocol::messages::ChangeConfigEvent;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let active_rt = tmp.path().join("cfg/openxr/1/active_runtime.json");
    let pico_manifest = tmp.path().join("cfg/pico-rs/openxr_pico_manifest.json");
    let openvr_paths = tmp.path().join("cfg/openvr/openvrpaths.vrpath");
    let openvr_backup = openvr_backup_path(&openvr_paths);
    let takeover_state = openvr_takeover_state_path(&pico_manifest);

    let fake_pico_so = tmp.path().join("bin/libopenxr_pico.so");
    fs::create_dir_all(fake_pico_so.parent().unwrap()).unwrap();
    fs::write(&fake_pico_so, b"ELF-PICO").unwrap();

    let steamvr_dir = tmp.path().join("steam/steamapps/common/SteamVR");
    let steamvr_so = steamvr_dir.join("bin/linux64/vrclient.so");
    fs::create_dir_all(steamvr_so.parent().unwrap()).unwrap();
    fs::write(&steamvr_so, b"ELF-STEAMVR").unwrap();
    let steam_manifest = steamvr_dir.join("steamxr_linux64.json");
    fs::write(
        &steam_manifest,
        r#"{"file_format_version":"1.0.0","runtime":{"name":"SteamVR","library_path":"./bin/linux64/vrclient.so"}}"#,
    )
    .unwrap();

    // 1) 运行期动态探测 xrizer：启动时目录不存在 -> 运行期安装后无需重启 switcher 即可感知并接管
    let dyn_xrizer = tmp.path().join("dynamic-xrizer");
    let prev_env = std::env::var_os(ENV_XRIZER_PATH);
    // SAFETY: 仅单测内串行设置并由闭包结束后恢复 PICO_XRIZER_PATH。
    unsafe {
        std::env::set_var(ENV_XRIZER_PATH, &dyn_xrizer);
    }
    let dyn_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut switcher = OpenXrRuntimeSwitcher::new(
            active_rt.clone(),
            pico_manifest.clone(),
            fake_pico_so.clone(),
        )
        .with_steamvr_manifest(Some(steam_manifest.clone()))
        .with_openvr_paths_file(Some(openvr_paths.clone()))
        .with_dynamic_xrizer_detection();

        assert_eq!(
            switcher.activation_view(None, None).xrizer_detected_path,
            None
        );

        // 运行期新安装 xrizer
        fs::create_dir_all(dyn_xrizer.join("bin/linux64")).unwrap();
        fs::write(
            dyn_xrizer.join("bin/linux64/vrclient.so"),
            b"ELF-XRIZER-DYN",
        )
        .unwrap();
        let after_install = switcher.activation_view(None, None);
        assert_eq!(
            after_install.xrizer_detected_path.as_deref(),
            Some(dyn_xrizer.to_string_lossy().as_ref())
        );
        switcher.set_system_openxr_runtime(true).unwrap();
        assert!(switcher.is_xrizer_currently_active());
        assert!(takeover_state.is_file());
        assert!(
            !openvr_backup.exists(),
            "首次接管前原无 openvrpaths.vrpath，不应生成 .pico-rs-backup"
        );
    }));
    unsafe {
        match prev_env {
            Some(v) => std::env::set_var(ENV_XRIZER_PATH, v),
            None => std::env::remove_var(ENV_XRIZER_PATH),
        }
    }
    if let Err(p) = dyn_res {
        std::panic::resume_unwind(p);
    }

    // 2) 原本无 openvrpaths.vrpath，迁移 xrizer 到新目录后再次激活：绝不能把旧 xrizer 路径误存进 .pico-rs-backup；
    //    随后卸载新 xrizer 并模拟重启：has_pending_openvr_restore 仍为 true，切回 SteamXr 彻底清除死路径与元数据
    let migrated_xrizer = tmp.path().join("migrated-xrizer");
    fs::create_dir_all(migrated_xrizer.join("bin/linux64")).unwrap();
    fs::write(
        migrated_xrizer.join("bin/linux64/vrclient.so"),
        b"ELF-XRIZER-MIGRATED",
    )
    .unwrap();
    let mut migrated_switcher = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(migrated_xrizer.clone()));
    migrated_switcher.set_system_openxr_runtime(true).unwrap();
    assert!(
        !openvr_backup.exists(),
        "xrizer 路径迁移后重复激活绝不能将旧 xrizer 路径误备份进 .pico-rs-backup"
    );
    assert!(migrated_switcher.is_xrizer_currently_active());

    // 卸载新 xrizer 并重启（xrizer_dir = None）：仍能识别待还原残留并彻底删除死路径
    fs::remove_dir_all(&migrated_xrizer).unwrap();
    let mut restarted_after_uninstall = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(None);
    let view_uninstalled =
        restarted_after_uninstall.activation_view(None, Some(OpenXrRuntimeChoice::SteamXr));
    assert!(!view_uninstalled.is_xrizer_active);
    assert!(view_uninstalled.has_pending_openvr_restore);
    assert!(!view_uninstalled.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));

    restarted_after_uninstall
        .set_system_openxr_runtime(false)
        .unwrap();
    assert!(
        !openvr_paths.exists(),
        "原本无 openvrpaths.vrpath 且 xrizer 已卸载重启后，切回外部 SteamVR 必须移除残留死路径"
    );
    assert!(!takeover_state.exists());
    assert!(
        !restarted_after_uninstall
            .activation_view(None, Some(OpenXrRuntimeChoice::SteamXr))
            .has_pending_openvr_restore
    );

    // 3) 有原 SteamVR openvrpaths.vrpath 备份但后续卸载了 xrizer 且 active_runtime.json 已被外部改回 SteamVR：
    //    仍报告 has_pending_openvr_restore == true、不判 unchanged、暴露修复目标，且切回 SteamXr 原样还原
    let orig_vrpath_bytes = format!(
        "{{\"jsonid\":\"vrpathreg\",\"runtime\":[\"{}\"],\"version\":1}}\n",
        steamvr_dir.display()
    )
    .into_bytes();
    fs::write(&openvr_paths, &orig_vrpath_bytes).unwrap();
    fs::create_dir_all(migrated_xrizer.join("bin/linux64")).unwrap();
    fs::write(
        migrated_xrizer.join("bin/linux64/vrclient.so"),
        b"ELF-XRIZER-V3",
    )
    .unwrap();
    let mut with_backup = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(migrated_xrizer.clone()));
    with_backup.set_system_openxr_runtime(true).unwrap();
    assert!(openvr_backup.is_file());

    // 外部程序将 active_runtime.json 改回 SteamVR 并卸载 xrizer
    let _ = fs::remove_file(&active_rt);
    unix_fs::symlink(&steam_manifest, &active_rt).unwrap();
    fs::remove_dir_all(&migrated_xrizer).unwrap();
    let mut pending_restore_switcher = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(None);
    let pending_view =
        pending_restore_switcher.activation_view(None, Some(OpenXrRuntimeChoice::SteamXr));
    assert!(pending_view.is_steamvr_active);
    assert!(!pending_view.is_xrizer_active);
    assert!(pending_view.has_pending_openvr_restore);
    assert!(!pending_view.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(
        pending_view.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    pending_restore_switcher
        .set_system_openxr_runtime(false)
        .unwrap();
    assert_eq!(fs::read(&openvr_paths).unwrap(), orig_vrpath_bytes);
    assert!(!openvr_backup.exists());
    assert!(!takeover_state.exists());

    // 4) 无线通道 Ch1 ChangeConfigEvent(GameRuntime) 在 active_runtime.json 已匹配但 openvrpaths.vrpath 失步时
    //    也必须同步修复或还原 openvrpaths.vrpath
    let xrizer_ch1 = tmp.path().join("ch1-xrizer");
    fs::create_dir_all(xrizer_ch1.join("bin/linux64")).unwrap();
    fs::write(
        xrizer_ch1.join("bin/linux64/vrclient.so"),
        b"ELF-XRIZER-CH1",
    )
    .unwrap();

    let shm = Arc::new(
        TrackingShmWriter::create(&format!("pico-ch1-xrizer-sync-{}", std::process::id())).unwrap(),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm));
    core.openxr_switcher = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(xrizer_ch1.clone()));
    core.openxr_switcher
        .set_system_openxr_runtime(true)
        .unwrap();
    core.config_store
        .set_openxr_preferred_runtime(Some(OpenXrRuntimeChoice::OpenXr));
    // 模拟外部程序将 openvrpaths.vrpath 覆写回 SteamVR，但 active_runtime.json 仍指向 PICO XR 且 preferred == OpenXr
    fs::write(&openvr_paths, &orig_vrpath_bytes).unwrap();
    assert!(core.openxr_switcher.is_pico_currently_active());
    assert!(!core.openxr_switcher.is_xrizer_currently_active());

    let conn_id = core.allocate_conn_id();
    core.channel_table.register_switch_control(1, &[2]).unwrap();
    let grant = core.media_gate.grant();
    let session = AuthorizedSession::new("Test HMD".to_owned(), "127.0.0.1".to_owned(), grant, shm);
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    let ch1_openxr = encode_ch1_mux_frame(
        1,
        &Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ChangeConfigEvent {
            config_json_string: r#"{"game":{"runtime":"openxr"}}"#.to_owned(),
        })),
    )
    .unwrap();
    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id,
        frame: pico_protocol::frame::MuxFrame {
            channel: 1,
            payload: ch1_openxr.slice(5..),
        },
    });
    assert!(
        core.openxr_switcher.is_xrizer_currently_active(),
        "头显 Ch1 发来 GameRuntime=OpenXr 时，即使 active_runtime.json 已指向 PICO 也应同步修复失步的 openvrpaths.vrpath"
    );

    // 切到 SteamXr 时同样同步还原 openvrpaths.vrpath
    let ch1_steamxr = encode_ch1_mux_frame(
        1,
        &Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ChangeConfigEvent {
            config_json_string: r#"{"game":{"runtime":"steamxr"}}"#.to_owned(),
        })),
    )
    .unwrap();
    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id,
        frame: pico_protocol::frame::MuxFrame {
            channel: 1,
            payload: ch1_steamxr.slice(5..),
        },
    });
    assert!(!core.openxr_switcher.is_xrizer_currently_active());
    assert_eq!(fs::read(&openvr_paths).unwrap(), orig_vrpath_bytes);
    assert!(!openvr_backup.exists());
    assert!(!takeover_state.exists());
}
