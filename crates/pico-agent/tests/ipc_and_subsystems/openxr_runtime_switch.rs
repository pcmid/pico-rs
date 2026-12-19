use std::fs;
use std::os::unix::fs as unix_fs;
use std::path::Path;
use std::sync::Arc;

use pico_agent::openxr_runtime::{OpenXrRuntimeSwitcher, OpenXrSwitchError, OpenXrSwitchValidator};
use pico_ipc::control::OpenXrRuntimeChoice;

// =============================================================================
// 3. OpenXR active_runtime.json 切换与写入/校验失败自动回滚
// =============================================================================

#[derive(Debug)]
struct FailingValidator;

impl OpenXrSwitchValidator for FailingValidator {
    fn validate_after_write(
        &self,
        _active_runtime_path: &Path,
        _expected_library_path: &Path,
    ) -> Result<(), OpenXrSwitchError> {
        Err(OpenXrSwitchError::Validation("模拟写后校验失败".to_owned()))
    }
}

#[test]
fn openxr_active_runtime_json_switch_and_rollback_on_regular_file_symlink_and_absent() {
    let tmp = tempfile::tempdir().unwrap();

    let active_a = tmp.path().join("case_a/active_runtime.json");
    fs::create_dir_all(active_a.parent().unwrap()).unwrap();
    let original_bytes =
        br#"{"file_format_version":"1.0.0","runtime":{"library_path":"/opt/orig.so"}}"#;
    fs::write(&active_a, original_bytes).unwrap();

    let mut switcher_a = OpenXrRuntimeSwitcher::new(
        active_a.clone(),
        tmp.path().join("case_a/pico_manifest.json"),
        tmp.path().join("case_a/nonexistent_libopenxr_pico.so"),
    );
    assert!(switcher_a.switch_to(OpenXrRuntimeChoice::OpenXr).is_err());
    assert!(
        !fs::symlink_metadata(&active_a)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&active_a).unwrap(), original_bytes);

    let active_b = tmp.path().join("case_b/active_runtime.json");
    fs::create_dir_all(active_b.parent().unwrap()).unwrap();
    let orig_target = tmp.path().join("case_b/steamvr_openxr.json");
    let fake_steam_lib = tmp.path().join("case_b/libsteam_oxr.so");
    fs::write(&fake_steam_lib, b"ELF").unwrap();
    fs::write(
        &orig_target,
        format!(
            r#"{{"file_format_version":"1.0.0","runtime":{{"library_path":"{}"}}}}"#,
            fake_steam_lib.display()
        ),
    )
    .unwrap();
    unix_fs::symlink(&orig_target, &active_b).unwrap();

    let fake_pico_lib = tmp.path().join("case_b/libopenxr_pico.so");
    fs::write(&fake_pico_lib, b"ELF").unwrap();

    let mut switcher_b = OpenXrRuntimeSwitcher::new(
        active_b.clone(),
        tmp.path().join("case_b/pico_manifest.json"),
        fake_pico_lib.clone(),
    )
    .with_validator(Box::new(FailingValidator));
    assert!(switcher_b.switch_to(OpenXrRuntimeChoice::OpenXr).is_err());
    assert!(
        fs::symlink_metadata(&active_b)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&active_b).unwrap(), orig_target);

    let mut switcher_c = OpenXrRuntimeSwitcher::new(
        active_b.clone(),
        tmp.path().join("case_b/pico_manifest.json"),
        fake_pico_lib.clone(),
    )
    .with_steamvr_manifest(Some(orig_target.clone()));
    switcher_c.set_system_openxr_runtime(true).unwrap();
    assert!(switcher_c.is_pico_currently_active());
    let written: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&active_b).unwrap()).unwrap();
    assert_eq!(
        written["runtime"]["library_path"],
        fake_pico_lib.to_string_lossy().as_ref()
    );

    switcher_c.set_system_openxr_runtime(false).unwrap();
    assert!(!switcher_c.is_pico_currently_active());
    assert_eq!(fs::read_link(&active_b).unwrap(), orig_target);

    let active_d = tmp.path().join("case_d/active_runtime.json");
    let mut switcher_d = OpenXrRuntimeSwitcher::new(
        active_d.clone(),
        tmp.path().join("case_d/pico_manifest.json"),
        tmp.path().join("case_d/missing.so"),
    );
    assert!(switcher_d.switch_to(OpenXrRuntimeChoice::OpenXr).is_err());
    assert!(!active_d.exists());
    assert!(fs::symlink_metadata(&active_d).is_err());
}

#[test]
fn vr_display_settings_wire_to_encode_config_session_json_and_live_status_fields() {
    use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
    use pico_agent::daemon_core::DaemonCore;
    use pico_agent::video_encoder::VideoCodecProfile;
    use pico_agent::wireless_stream::{
        VrEncodeScalingMode, VrStereoEncodeConfig, resolve_codec_profile_with_capabilities,
        resolve_supported_codec_profile_for_host,
    };
    use pico_ipc::control::{
        ConnectionStateView, ControlCommand, HostCapabilities, StreamingSettings,
        VideoAndMemoryCapabilities, VideoCodecCapability, VrCodecPreference, VrResolutionPreset,
    };
    use pico_ipc::shm::{BatteryTelemetryUpdate, TrackingShmWriter};
    use pico_protocol::media::encode_vr_game_session_config_json_with_bit_depth;

    // 1) StreamingSettings -> VrStereoEncodeConfig 映射与编码能力协商回退
    let mut settings = StreamingSettings::default();
    settings.set_game_resolution_and_clamp(VrResolutionPreset::Ultra);
    settings.set_active_game_bitrate_mbps(420);
    settings.set_game_codec_and_clamp(VrCodecPreference::Hevc10Bit);
    settings.game_frame_buffer = false;

    let caps_with_10bit = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            supported_codecs: vec![
                VideoCodecCapability::H264,
                VideoCodecCapability::Hevc,
                VideoCodecCapability::Hevc10Bit,
            ],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    let caps_h264_hevc_only = vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc];
    let caps_h264_only = vec![VideoCodecCapability::H264];

    let enc_10bit = VrStereoEncodeConfig::from_streaming_settings(
        &settings,
        VrEncodeScalingMode::LinearDirect,
        90,
    );
    assert_eq!(enc_10bit.src_eye_width, 3120);
    assert_eq!(enc_10bit.src_eye_height, 3120);
    assert_eq!(enc_10bit.total_bitrate_mbps, 420);
    assert_eq!(enc_10bit.preferred_codec, VideoCodecProfile::Hevc10Bit);

    // 完整支持 10-bit 时直接保留 HEVC 10-bit
    assert_eq!(
        resolve_codec_profile_with_capabilities(
            &caps_with_10bit.video_and_memory.supported_codecs,
            enc_10bit.preferred_codec,
        ),
        Some(VideoCodecProfile::Hevc10Bit)
    );
    // 本机 GPU 不支持 HEVC 10-bit 时安全回退到 8-bit HEVC
    assert_eq!(
        resolve_codec_profile_with_capabilities(&caps_h264_hevc_only, enc_10bit.preferred_codec),
        Some(VideoCodecProfile::Hevc8Bit)
    );
    // 仅支持 H.264 时通过 resolve_supported_codec_profile_for_host 自动降级到 H.264
    let resolved_h264 = resolve_supported_codec_profile_for_host(
        None,
        &caps_h264_only,
        VideoCodecProfile::Hevc10Bit,
    );
    assert_eq!(resolved_h264, VideoCodecProfile::H264);

    // 2) VR 会话 config_json 下发真实反映 resolution / bitrateMbps / codec / bitDepth / frameBuffer
    let cfg_json_str = encode_vr_game_session_config_json_with_bit_depth(
        &settings,
        enc_10bit.src_eye_width,
        enc_10bit.src_eye_height,
        enc_10bit.total_bitrate_mbps,
        90.0,
        "hevc",
        10,
    )
    .unwrap();
    let cfg_json: serde_json::Value = serde_json::from_str(&cfg_json_str).unwrap();
    assert_eq!(cfg_json["resolution"]["width"].as_u64(), Some(3120));
    assert_eq!(cfg_json["resolution"]["height"].as_u64(), Some(3120));
    assert_eq!(cfg_json["bitrateMbps"].as_u64(), Some(420));
    assert_eq!(cfg_json["codec"].as_str(), Some("hevc"));
    assert_eq!(cfg_json["bitDepth"].as_u64(), Some(10));
    assert_eq!(cfg_json["frameBuffer"].as_bool(), Some(false));

    // 3) DaemonCore 接入 4 项 VR 字段更新、PICOTRK2 手柄电量同步（未上报为 None）与 host_gpu_name
    let shm = Arc::new(TrackingShmWriter::create("pico-vr-status-fields-test").unwrap());
    let (mut core, _rx) = DaemonCore::new(Arc::clone(&shm));
    core.set_host_capabilities(caps_with_10bit);
    core.set_host_gpu_name(Some("Mock Vulkan GPU 16GB".to_owned()));

    core.execute_control_command(None, ControlCommand::UpdateStreamingSettings(settings))
        .expect("仅修改 4 项 VR 游戏显示字段也必须成功应用并同步编码配置");
    assert_eq!(core.current_vr_encode_config().src_eye_width, 3120);
    assert_eq!(core.current_vr_encode_config().src_eye_height, 3120);
    assert_eq!(core.current_vr_encode_config().total_bitrate_mbps, 420);
    assert_eq!(
        core.current_vr_encode_config().preferred_codec,
        VideoCodecProfile::Hevc10Bit
    );

    // 挂载授权会话：初始未收到手柄电量时必须保持 None（绝不伪造百分比）
    let conn_id = core.allocate_conn_id();
    let grant = core.media_gate.grant();
    let session = AuthorizedSession::new(
        "PICO 4 Ultra".to_owned(),
        "192.168.51.20".to_owned(),
        grant,
        Arc::clone(&shm),
    );
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    let snap_initial = core.build_current_state_view();
    assert_eq!(
        snap_initial.host_gpu_name.as_deref(),
        Some("Mock Vulkan GPU 16GB")
    );
    match &snap_initial.connection_state {
        ConnectionStateView::Authorized(a) => {
            assert_eq!(a.left_controller_battery_percent, None);
            assert_eq!(a.right_controller_battery_percent, None);
        }
        other => panic!("期望 Authorized，实际={other:?}"),
    }

    // 通过 PICOTRK2 原子槽写入左手柄 68%、右手柄未上报(0) -> 同步后左手 68%，右手仍为 None
    shm.update_battery(&BatteryTelemetryUpdate {
        hmd_percent: 82,
        left_controller_percent: 68,
        right_controller_percent: 0,
        hmd_charging: false,
        left_controller_charging: false,
        right_controller_charging: false,
    });
    let snap_with_bat = core.build_current_state_view();
    match &snap_with_bat.connection_state {
        ConnectionStateView::Authorized(a) => {
            assert_eq!(a.left_controller_battery_percent, Some(68));
            assert_eq!(a.right_controller_battery_percent, None);
        }
        other => panic!("期望 Authorized，实际={other:?}"),
    }
}

#[test]
fn review_r1_p1_vulkan_video_codec_alignment_and_openxr_failed_switch_backup_isolation() {
    use pico_agent::daemon_core::DaemonCore;
    use pico_agent::gpu_vulkan::VulkanGpuContext;
    use pico_agent::video_encoder::VideoCodecProfile;
    use pico_agent::wireless_stream::resolve_supported_codec_profile;
    use pico_ipc::control::{
        ControlCommand, HostCapabilities, StreamingSettings, VideoAndMemoryCapabilities,
        VideoCodecCapability, VideoEncoderBackendKind, VrCodecPreference,
    };
    use pico_ipc::shm::TrackingShmWriter;

    // 1) P1-1: set_host_capabilities / set_host_capabilities_and_gpu_name must call
    //    sync_vr_encode_config_from_streaming() and downgrade using Vulkan Video capabilities
    //    (not polluted by NVENC/VA-API 10-bit or AV1 in supported_codecs).
    let shm = Arc::new(TrackingShmWriter::create("pico-r1-p1-codec-align-test").unwrap());
    let (mut core, _rx) = DaemonCore::new(Arc::clone(&shm));

    let mut req_10bit = StreamingSettings::default();
    req_10bit.set_game_codec_and_clamp(VrCodecPreference::Hevc10Bit);
    core.execute_control_command(None, ControlCommand::UpdateStreamingSettings(req_10bit))
        .unwrap();
    // Before async capability probe completes, preferred is Hevc10Bit
    assert_eq!(
        core.current_vr_encode_config().preferred_codec,
        VideoCodecProfile::Hevc10Bit
    );

    // Async probe finishes: Vulkan Video only has H264/Hevc (no 10-bit)
    let caps_vk_8bit_only = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    core.set_host_capabilities(caps_vk_8bit_only);
    assert_eq!(
        core.current_vr_resolved_codec(),
        VideoCodecProfile::Hevc8Bit,
        "set_host_capabilities must re-sync vr_resolved_codec and downgrade 10-bit to 8-bit HEVC when Vulkan Video lacks Main10/P010"
    );

    // Next update via set_host_capabilities_and_gpu_name where Vulkan Video only supports H.264
    let caps_vk_h264_only = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    core.set_host_capabilities_and_gpu_name(caps_vk_h264_only, Some("Vulkan Test GPU".to_owned()));
    assert_eq!(
        core.current_vr_resolved_codec(),
        VideoCodecProfile::H264,
        "set_host_capabilities_and_gpu_name must re-sync vr_resolved_codec and downgrade to H.264"
    );

    // Verify real VulkanGpuContext profile-level queries stay consistent with resolve_supported_codec_profile
    if let Ok(ctx) = VulkanGpuContext::new_default() {
        let vk_list = ctx.vulkan_video_encode_codecs();
        assert_eq!(
            vk_list.contains(&VideoCodecCapability::H264),
            ctx.supports_vulkan_video_h264()
        );
        assert_eq!(
            vk_list.contains(&VideoCodecCapability::Hevc),
            ctx.supports_vulkan_video_h265()
        );
        assert_eq!(
            vk_list.contains(&VideoCodecCapability::Hevc10Bit),
            ctx.supports_vulkan_video_h265_10bit()
        );
        if ctx.supports_vulkan_video_h265_10bit() {
            assert_eq!(
                resolve_supported_codec_profile(&ctx, VideoCodecProfile::Hevc10Bit),
                Some(VideoCodecProfile::Hevc10Bit)
            );
        } else if ctx.supports_vulkan_video_h265() {
            assert_eq!(
                resolve_supported_codec_profile(&ctx, VideoCodecProfile::Hevc10Bit),
                Some(VideoCodecProfile::Hevc8Bit)
            );
        } else if ctx.supports_vulkan_video_h264() {
            assert_eq!(
                resolve_supported_codec_profile(&ctx, VideoCodecProfile::Hevc10Bit),
                Some(VideoCodecProfile::H264)
            );
        } else {
            assert_eq!(
                resolve_supported_codec_profile(&ctx, VideoCodecProfile::Hevc10Bit),
                None
            );
        }
    }

    // 2) P1-2: Failed OpenXrRuntimeSwitcher::switch_to must NEVER pollute saved_original
    let tmp = tempfile::tempdir().unwrap();
    let active_path = tmp.path().join("openxr/active_runtime.json");
    let pico_manifest = tmp.path().join("openxr/pico_manifest.json");
    let fake_pico_lib = tmp.path().join("openxr/libopenxr_pico.so");
    fs::create_dir_all(active_path.parent().unwrap()).unwrap();
    fs::write(&fake_pico_lib, b"ELF").unwrap();

    let mut switcher = OpenXrRuntimeSwitcher::new(
        active_path.clone(),
        pico_manifest.clone(),
        fake_pico_lib.clone(),
    );
    assert!(!switcher.can_rollback());

    // First call: switch_to(SteamXr) while active_runtime.json is absent & no SteamVR manifest -> fails
    assert!(switcher.switch_to(OpenXrRuntimeChoice::SteamXr).is_err());
    assert!(
        !switcher.can_rollback(),
        "failed switch_to(SteamXr) must not pollute saved_original"
    );
    assert!(!active_path.exists());

    // Failed switch_to(OpenXr) via validator must also NOT pollute saved_original
    let mut failing_switcher = OpenXrRuntimeSwitcher::new(
        active_path.clone(),
        pico_manifest.clone(),
        fake_pico_lib.clone(),
    )
    .with_validator(Box::new(FailingValidator));
    assert!(
        failing_switcher
            .switch_to(OpenXrRuntimeChoice::OpenXr)
            .is_err()
    );
    assert!(
        !failing_switcher.can_rollback(),
        "failed switch_to(OpenXr) must not pollute saved_original"
    );

    // Now an original SteamVR active_runtime.json appears; switch_to(OpenXr) succeeds and captures THAT real original
    let orig_steamvr_bytes =
        br#"{"file_format_version":"1.0.0","runtime":{"library_path":"/opt/steamvr.so"}}"#;
    fs::write(&active_path, orig_steamvr_bytes).unwrap();
    switcher.switch_to(OpenXrRuntimeChoice::OpenXr).unwrap();
    assert!(switcher.is_pico_currently_active());
    assert!(switcher.can_rollback());

    // Switching back to SteamXr restores the exact real original SteamVR bytes (not polluted Absent!)
    switcher.switch_to(OpenXrRuntimeChoice::SteamXr).unwrap();
    assert!(!switcher.is_pico_currently_active());
    assert_eq!(fs::read(&active_path).unwrap(), orig_steamvr_bytes);
}

#[test]
fn openxr_steamvr_auto_detect_relative_lib_path_and_can_rollback_accuracy() {
    use pico_agent::openxr_runtime::{
        detect_steamvr_openxr_manifest_from_roots, is_valid_steamvr_manifest_file,
    };

    let tmp = tempfile::tempdir().unwrap();

    // 1) Leftover uninstalled SteamVR directory without steamxr_linux64.json (or with missing vrclient.so) must NOT be detected
    let broken_steam_root = tmp.path().join("steam_broken");
    let broken_steamvr_dir = broken_steam_root.join("steamapps/common/SteamVR");
    fs::create_dir_all(broken_steamvr_dir.join("bin/linux64")).unwrap();
    fs::write(
        broken_steamvr_dir.join("bin/linux64/vrcompositor.real"),
        b"LEFTOVER",
    )
    .unwrap();
    assert_eq!(
        detect_steamvr_openxr_manifest_from_roots(std::slice::from_ref(&broken_steam_root)),
        None
    );

    let dangling_manifest = broken_steamvr_dir.join("steamxr_linux64.json");
    fs::write(
        &dangling_manifest,
        r#"{"file_format_version":"1.0.0","runtime":{"library_path":"bin/linux64/vrclient.so","name":"SteamVR"}}"#,
    )
    .unwrap();
    assert!(!is_valid_steamvr_manifest_file(&dangling_manifest));
    assert_eq!(
        detect_steamvr_openxr_manifest_from_roots(std::slice::from_ref(&broken_steam_root)),
        None
    );

    // 2) Secondary Steam library declared in libraryfolders.vdf with relative library_path ("bin/linux64/vrclient.so") IS detected
    let secondary_lib = tmp.path().join("mnt_games/SteamLibrary");
    let valid_steamvr_dir = secondary_lib.join("steamapps/common/SteamVR");
    let valid_vrclient_so = valid_steamvr_dir.join("bin/linux64/vrclient.so");
    fs::create_dir_all(valid_vrclient_so.parent().unwrap()).unwrap();
    fs::write(&valid_vrclient_so, b"ELF-VRCLIENT").unwrap();
    let valid_manifest = valid_steamvr_dir.join("steamxr_linux64.json");
    fs::write(
        &valid_manifest,
        r#"{"file_format_version":"1.0.0","runtime":{"library_path":"bin/linux64/vrclient.so","name":"SteamVR"}}"#,
    )
    .unwrap();
    assert!(is_valid_steamvr_manifest_file(&valid_manifest));

    let vdf = format!(
        "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n}}\n",
        broken_steam_root.display(),
        secondary_lib.display()
    );
    fs::write(
        broken_steam_root.join("steamapps/libraryfolders.vdf"),
        vdf.as_bytes(),
    )
    .unwrap();
    assert_eq!(
        detect_steamvr_openxr_manifest_from_roots(std::slice::from_ref(&broken_steam_root)),
        Some(valid_manifest.clone())
    );

    // 3) can_rollback() is false when active_runtime.json was Absent or already a self-symlink to pico_manifest, and no SteamVR exists
    let active_rt = tmp.path().join("cfg/openxr/1/active_runtime.json");
    let pico_manifest = tmp.path().join("cfg/pico-rs/openxr_pico_manifest.json");
    let fake_pico_so = tmp.path().join("cfg/pico-rs/libopenxr_pico.so");
    fs::create_dir_all(fake_pico_so.parent().unwrap()).unwrap();
    fs::write(&fake_pico_so, b"ELF-PICO").unwrap();

    let mut switcher_no_steam = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    );
    assert!(!switcher_no_steam.can_rollback());
    switcher_no_steam.set_system_openxr_runtime(true).unwrap();
    assert!(switcher_no_steam.is_pico_currently_active());
    assert!(
        !switcher_no_steam.can_rollback(),
        "saved_original == Absent without SteamVR must NOT claim can_rollback == true"
    );
    assert!(
        switcher_no_steam.set_system_openxr_runtime(false).is_err(),
        "switching to SteamVR without SteamVR or restorable original must fail cleanly without deleting active_runtime.json"
    );
    assert!(switcher_no_steam.is_pico_currently_active());

    // Restarting switcher when active_runtime.json is ALREADY symlinked to pico_manifest also reports can_rollback == false
    let mut restarted_no_steam = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    );
    assert!(restarted_no_steam.is_pico_currently_active());
    assert!(!restarted_no_steam.can_rollback());
    restarted_no_steam.set_system_openxr_runtime(true).unwrap();
    assert!(
        !restarted_no_steam.can_rollback(),
        "saved_original == Symlink(pico_manifest) without SteamVR must NOT claim can_rollback == true"
    );

    // If active_runtime.json was originally a regular file (not symlink) pointing to fake_pico_so,
    // switching to OpenXr and then attempting switch_to(SteamXr) without SteamVR must also reject cleanly!
    fs::remove_file(&active_rt).unwrap();
    let regular_pico_bytes = format!(
        r#"{{"file_format_version":"1.0.0","runtime":{{"name":"pico-rs","library_path":"{}"}}}}"#,
        fake_pico_so.display()
    );
    fs::write(&active_rt, regular_pico_bytes.as_bytes()).unwrap();
    let mut regular_pico_switcher = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    );
    assert!(regular_pico_switcher.is_pico_currently_active());
    assert!(!regular_pico_switcher.can_rollback());
    regular_pico_switcher
        .switch_to(OpenXrRuntimeChoice::OpenXr)
        .unwrap();
    assert!(!regular_pico_switcher.can_rollback());
    assert!(
        regular_pico_switcher
            .switch_to(OpenXrRuntimeChoice::SteamXr)
            .is_err(),
        "saved_original == RegularFile(pico_library_path) without SteamVR must NOT pretend switch_to(SteamXr) succeeded"
    );
    assert!(regular_pico_switcher.is_pico_currently_active());

    // 4) With detected valid SteamVR manifest (using relative library_path), can_rollback == true and switching to SteamVR & back succeeds!
    let mut switcher_with_steam =
        OpenXrRuntimeSwitcher::new(active_rt.clone(), pico_manifest, fake_pico_so)
            .with_steamvr_manifest(Some(valid_manifest.clone()));
    assert!(switcher_with_steam.can_rollback());
    switcher_with_steam
        .set_system_openxr_runtime(false)
        .expect("switching to SteamVR with relative library_path must succeed");
    assert!(!switcher_with_steam.is_pico_currently_active());
    assert_eq!(fs::read_link(&active_rt).unwrap(), valid_manifest);
    switcher_with_steam
        .set_system_openxr_runtime(true)
        .expect("switching back to PICO XR must succeed");
    assert!(switcher_with_steam.is_pico_currently_active());
}
