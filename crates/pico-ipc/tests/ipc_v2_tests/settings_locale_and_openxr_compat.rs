#[test]
fn streaming_settings_and_status_views_serde_default_backward_compat_and_vr_bitrate_rules() {
    use pico_ipc::control::{
        AuthorizedSessionView, DaemonStateView, DesktopDisplayStreamStatView,
        MAX_VR_BITRATE_AVC_HIGH_MBPS, MAX_VR_BITRATE_STANDARD_MBPS, MIN_VR_BITRATE_MBPS,
        StreamingSettings, StreamingTelemetryView, VrCodecPreference, VrResolutionPreset,
        clamp_vr_bitrate_mbps, friendly_headset_name, max_vr_bitrate_mbps,
        validate_vr_bitrate_mbps,
    };

    // 1) SPARROW / swan 原生头显名称映射
    assert_eq!(friendly_headset_name("swan"), "PICO Space Pro");
    assert_eq!(friendly_headset_name("SWAN"), "PICO Space Pro");
    assert_eq!(friendly_headset_name("SPARROW"), "PICO 4 Ultra");
    assert_eq!(friendly_headset_name("sparrow"), "PICO 4 Ultra");

    // 2) 旧版 StreamingSettings JSON（缺失 4 个 VR 游戏显示新字段）必须无损反序列化并填充原生默认值
    let legacy_streaming_json = r#"{
        "desktop_sharpen_pct": 80,
        "desktop_mipmap_bias": -0.35,
        "desktop_clipboard": true,
        "game_performance_panel": true,
        "game_asw": false,
        "game_sharpen_pct": 75,
        "game_super_resolution": false,
        "game_color_mode": "default",
        "game_gamma_ui": 1.0,
        "developer_mode": false,
        "alpha_enabled": false,
        "depth_enabled": false,
        "vst_chroma_key": null,
        "game_hand_tracking": false,
        "game_controller_sensitivity_pct": 50,
        "game_face_tracking": "Off",
        "game_runtime": "steamxr",
        "game_auto_bitrate": true,
        "audio_desktop_spatial_enabled": true,
        "audio_mic_enabled": true,
        "audio_output": "both"
    }"#;
    let decoded: StreamingSettings = serde_json::from_str(legacy_streaming_json)
        .expect("旧版 StreamingSettings JSON 必须向后兼容");
    assert_eq!(decoded.desktop_sharpen_pct, 80);
    assert_eq!(decoded.game_resolution, VrResolutionPreset::Sd);
    assert_eq!(decoded.game_codec, VrCodecPreference::Avc);
    assert!(decoded.game_frame_buffer);
    assert_eq!(decoded.active_game_bitrate_mbps(), 60);
    assert!(decoded.validate().is_ok());

    // 3) 旧版 AuthorizedSessionView / StreamingTelemetryView / DaemonStateView JSON（缺失新增状态字段）必须向后兼容
    let legacy_auth_json = r#"{
        "hmd_name": "PICO 4 Ultra",
        "peer_ip": "192.168.51.20",
        "pch_active": true,
        "virtual_display_count": 1,
        "hmd_battery_percent": 85,
        "is_dp_vr": false
    }"#;
    let auth: AuthorizedSessionView = serde_json::from_str(legacy_auth_json)
        .expect("旧版 AuthorizedSessionView JSON 必须向后兼容");
    assert_eq!(auth.left_controller_battery_percent, None);
    assert_eq!(auth.right_controller_battery_percent, None);

    let legacy_stream_tele_json = r#"{
        "mode": "Desktop",
        "encoder_backend": "VA-API",
        "codec_name": "HEVC",
        "visible_width": 1920,
        "visible_height": 1080,
        "coded_width": 1920,
        "coded_height": 1088,
        "active_video_tracks": 1,
        "push_fps": 60.0,
        "push_bitrate_kbps": 18000,
        "target_bitrate_kbps": 20000,
        "pushed_frame_count": 300,
        "udp_probe_rtt_us": 2500,
        "udp_probe_loss_ratio": 0.0,
        "udp_probe_active": true
    }"#;
    let stream_tele: StreamingTelemetryView = serde_json::from_str(legacy_stream_tele_json)
        .expect("旧版 StreamingTelemetryView JSON 必须向后兼容");
    assert!(stream_tele.desktop_displays.is_empty());

    let mut legacy_daemon_val = serde_json::to_value(DaemonStateView::default()).unwrap();
    legacy_daemon_val
        .as_object_mut()
        .unwrap()
        .remove("host_gpu_name");
    let daemon: DaemonStateView =
        serde_json::from_value(legacy_daemon_val).expect("旧版 DaemonStateView JSON 必须向后兼容");
    assert_eq!(daemon.host_gpu_name, None);
    assert!(daemon.streaming_telemetry.desktop_displays.is_empty());

    // 4) 新字段完整往返序列化
    let with_displays = StreamingTelemetryView {
        target_fps: 60,
        hmd_reported_fps: 60,
        wifi_band: Some("5 GHz".to_owned()),
        wifi_channel: Some("149".to_owned()),
        wifi_link_speed: Some("1200 Mbps".to_owned()),
        wifi_rssi_dbm: Some(-48),
        wifi_rssi_raw: Some("-48 dBm".to_owned()),
        desktop_displays: vec![DesktopDisplayStreamStatView {
            display_name: "DP-1".to_owned(),
            width: 2560,
            height: 1440,
            fps: 60,
            target_fps: 60,
        }],
        ..StreamingTelemetryView::default()
    };
    let roundtrip: StreamingTelemetryView =
        serde_json::from_str(&serde_json::to_string(&with_displays).unwrap()).unwrap();
    assert_eq!(roundtrip.desktop_displays.len(), 1);
    assert_eq!(roundtrip.desktop_displays[0].display_name, "DP-1");
    assert_eq!(roundtrip.desktop_displays[0].fps, 60);
    assert_eq!(roundtrip.desktop_displays[0].target_fps, 60);
    assert_eq!(roundtrip.wifi_band.as_deref(), Some("5 GHz"));
    assert_eq!(roundtrip.wifi_link_speed.as_deref(), Some("1200 Mbps"));
    assert_eq!(roundtrip.wifi_rssi_dbm, Some(-48));

    // 5) 8 档清晰度默认推荐码率、高画质风险档位判定与 AVC 1000 Mbps / 其余 600 Mbps 边界校验
    let expected_presets = [
        (VrResolutionPreset::Smooth, 1728, 20, false, false),
        (VrResolutionPreset::Sd, 1920, 60, false, false),
        (VrResolutionPreset::Hd, 2208, 100, false, true),
        (VrResolutionPreset::Uhd, 2592, 150, false, true),
        (VrResolutionPreset::Ultra, 3120, 150, true, true),
        (VrResolutionPreset::UltraPlus, 3480, 150, true, true),
        (VrResolutionPreset::Legend, 4320, 150, true, true),
        (VrResolutionPreset::LegendPlus, 5184, 150, true, true),
    ];
    assert_eq!(VrResolutionPreset::ALL.len(), 8);
    for (preset, side, rec_mbps, risk, allows_1000) in expected_presets {
        assert_eq!(preset.eye_pixels(), side);
        assert_eq!(preset.default_bitrate_mbps(), rec_mbps);
        assert_eq!(preset.is_high_quality_risk(), risk);
        assert_eq!(preset.allows_1000_mbps_for_avc(), allows_1000);
        assert_eq!(
            max_vr_bitrate_mbps(preset, VrCodecPreference::Avc),
            if allows_1000 {
                MAX_VR_BITRATE_AVC_HIGH_MBPS
            } else {
                MAX_VR_BITRATE_STANDARD_MBPS
            }
        );
        for other_codec in [
            VrCodecPreference::Hevc,
            VrCodecPreference::Hevc10Bit,
            VrCodecPreference::Av1,
        ] {
            assert_eq!(
                max_vr_bitrate_mbps(preset, other_codec),
                MAX_VR_BITRATE_STANDARD_MBPS
            );
        }
    }

    assert_eq!(
        clamp_vr_bitrate_mbps(VrResolutionPreset::Hd, VrCodecPreference::Avc, 5),
        MIN_VR_BITRATE_MBPS
    );
    assert_eq!(
        clamp_vr_bitrate_mbps(VrResolutionPreset::Hd, VrCodecPreference::Avc, 1500),
        MAX_VR_BITRATE_AVC_HIGH_MBPS
    );
    assert_eq!(
        clamp_vr_bitrate_mbps(VrResolutionPreset::Sd, VrCodecPreference::Avc, 800),
        MAX_VR_BITRATE_STANDARD_MBPS
    );
    assert_eq!(
        clamp_vr_bitrate_mbps(VrResolutionPreset::Legend, VrCodecPreference::Hevc, 800),
        MAX_VR_BITRATE_STANDARD_MBPS
    );
    assert!(validate_vr_bitrate_mbps(VrResolutionPreset::Hd, VrCodecPreference::Avc, 950).is_ok());
    assert!(validate_vr_bitrate_mbps(VrResolutionPreset::Sd, VrCodecPreference::Avc, 650).is_err());
    assert!(
        validate_vr_bitrate_mbps(VrResolutionPreset::Legend, VrCodecPreference::Av1, 650).is_err()
    );

    // 6) 按清晰度档位独立记忆码率 + 切编码方式自动钳制 + 重置恢复默认
    let mut s = StreamingSettings::default();
    assert!(s.is_game_display_default());
    assert!(s.is_audio_default());

    s.set_game_resolution_and_clamp(VrResolutionPreset::Hd);
    assert_eq!(s.active_game_bitrate_mbps(), 100);
    assert_eq!(s.set_active_game_bitrate_mbps(850), 850);

    // 切到标清时标清依然记忆自己的 60 Mbps；再切回高清仍记得 850 Mbps
    s.set_game_resolution_and_clamp(VrResolutionPreset::Sd);
    assert_eq!(s.active_game_bitrate_mbps(), 60);
    assert_eq!(s.set_active_game_bitrate_mbps(120), 120);

    s.set_game_resolution_and_clamp(VrResolutionPreset::Hd);
    assert_eq!(s.active_game_bitrate_mbps(), 850);

    // 高清 + AVC 850 Mbps 切至 HEVC 时自动裁剪到 600 Mbps 并保持校验合法
    let clamped = s.set_game_codec_and_clamp(VrCodecPreference::Hevc);
    assert_eq!(clamped, 600);
    assert_eq!(s.active_game_bitrate_mbps(), 600);
    assert!(s.validate().is_ok());
    assert!(!s.is_game_display_default());

    // 重置游戏显示后各档记忆码率一并恢复默认值
    s.reset_game_display_defaults();
    assert!(s.is_game_display_default());
    assert_eq!(s.game_resolution, VrResolutionPreset::Sd);
    assert_eq!(s.game_codec, VrCodecPreference::Avc);
    assert!(s.game_frame_buffer);
    assert_eq!(s.game_bitrate.get(VrResolutionPreset::Hd), 100);
    assert_eq!(s.game_bitrate.get(VrResolutionPreset::Sd), 60);
}

#[test]
fn posix_locale_env_priority_parsing_and_ui_language_ipc_backward_compat() {
    use std::collections::HashMap;

    use pico_ipc::control::{
        ControlCommand, DaemonStateView, UiLanguagePreference, UiLocale, contains_cjk,
        parse_posix_locale_tag, resolve_locale_from_env_lookup,
    };

    let lookup_from = |pairs: &[(&str, &str)]| {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        resolve_locale_from_env_lookup(UiLanguagePreference::Auto, |k| map.get(k).cloned())
    };

    // 1) Tag parsing rules
    for zh_tag in [
        "zh_CN.UTF-8",
        "zh_CN",
        "zh-CN",
        "zh_Hans",
        "zh-Hans-CN",
        "zh",
        "ZH_cn.utf8",
    ] {
        assert_eq!(
            parse_posix_locale_tag(zh_tag),
            UiLocale::ZhCn,
            "tag {zh_tag} should map to ZhCn"
        );
    }
    for en_tag in [
        "en_US.UTF-8",
        "en_GB",
        "C",
        "C.UTF-8",
        "POSIX",
        "fr_FR.UTF-8",
        "",
        "   ",
    ] {
        assert_eq!(
            parse_posix_locale_tag(en_tag),
            UiLocale::En,
            "tag {en_tag} should map to En"
        );
    }

    // 2) Env priority: LC_ALL > LC_MESSAGES > LANG > LANGUAGE (skip empty)
    assert_eq!(
        lookup_from(&[
            ("LC_ALL", "en_US.UTF-8"),
            ("LC_MESSAGES", "zh_CN.UTF-8"),
            ("LANG", "zh_CN.UTF-8"),
            ("LANGUAGE", "zh_CN:en_US"),
        ]),
        UiLocale::En
    );
    assert_eq!(
        lookup_from(&[
            ("LC_ALL", ""),
            ("LC_MESSAGES", "zh_CN.UTF-8"),
            ("LANG", "en_US.UTF-8"),
        ]),
        UiLocale::ZhCn
    );
    assert_eq!(
        lookup_from(&[
            ("LC_ALL", "   "),
            ("LC_MESSAGES", ""),
            ("LANG", "zh_Hans.UTF-8"),
            ("LANGUAGE", "en_US"),
        ]),
        UiLocale::ZhCn
    );
    assert_eq!(
        lookup_from(&[("LANG", ""), ("LANGUAGE", "zh_CN:en_US")]),
        UiLocale::ZhCn
    );
    assert_eq!(lookup_from(&[("LANGUAGE", ":zh_CN:en_US")]), UiLocale::ZhCn);
    assert_eq!(lookup_from(&[("LANGUAGE", "en_US:zh_CN")]), UiLocale::En);
    assert_eq!(lookup_from(&[("LANG", "C")]), UiLocale::En);
    assert_eq!(lookup_from(&[]), UiLocale::En);

    // 3) UiLanguagePreference resolution and legacy JSON backward-compat
    assert_eq!(
        UiLanguagePreference::ZhCn.resolve_with(|_| Some("en_US.UTF-8".to_owned())),
        UiLocale::ZhCn
    );
    assert_eq!(
        UiLanguagePreference::En.resolve_with(|_| Some("zh_CN.UTF-8".to_owned())),
        UiLocale::En
    );
    assert_eq!(
        UiLanguagePreference::Auto
            .resolve_with(|k| (k == "LANG").then(|| "zh_CN.UTF-8".to_owned())),
        UiLocale::ZhCn
    );

    let mut raw = serde_json::to_value(DaemonStateView::default()).unwrap();
    raw.as_object_mut().unwrap().remove("ui_language");
    let legacy: DaemonStateView = serde_json::from_value(raw).unwrap();
    assert_eq!(legacy.ui_language, UiLanguagePreference::Auto);

    let cmd = ControlCommand::SetUiLanguage(UiLanguagePreference::En);
    let cmd_json = serde_json::to_string(&cmd).unwrap();
    let cmd_back: ControlCommand = serde_json::from_str(&cmd_json).unwrap();
    assert_eq!(cmd_back, cmd);

    assert!(contains_cjk("简体中文"));
    assert!(!contains_cjk("English ASCII 123 !@#"));

    // 4) VideoAndMemoryCapabilities supported_codecs directly represents verified Vulkan Video codecs
    use pico_ipc::control::{
        VideoAndMemoryCapabilities, VideoCodecCapability, VideoEncoderBackendKind,
    };
    let legacy_vm_json = r#"{
        "available_encoder_backends": ["VulkanVideo"],
        "supported_codecs": ["H264", "Hevc", "Hevc10Bit"],
        "vulkan_external_memory_dma_buf": true,
        "vulkan_external_memory_opaque_fd": false,
        "vulkan_external_semaphore_fd": true
    }"#;
    let legacy_vm: VideoAndMemoryCapabilities = serde_json::from_str(legacy_vm_json).unwrap();
    assert_eq!(
        legacy_vm.available_encoder_backends,
        vec![VideoEncoderBackendKind::VulkanVideo]
    );
    assert_eq!(
        legacy_vm.supported_codecs,
        vec![
            VideoCodecCapability::H264,
            VideoCodecCapability::Hevc,
            VideoCodecCapability::Hevc10Bit,
        ]
    );
}

#[test]
fn openxr_runtime_activation_view_pure_decision_matrix() {
    use pico_ipc::control::{OpenXrRuntimeActivationView, OpenXrRuntimeChoice};

    let mk = |is_pico_active: bool,
              is_steamvr_active: bool,
              preferred_runtime: Option<OpenXrRuntimeChoice>,
              can_rollback: bool| OpenXrRuntimeActivationView {
        is_pico_active,
        is_steamvr_active,
        preferred_runtime,
        active_manifest_path: None,
        can_rollback,
        last_error: None,
        ..OpenXrRuntimeActivationView::default()
    };

    // 1) 无 SteamVR 且无可回滚备份（can_rollback == false）
    let no_steam_empty = mk(false, false, None, false);
    assert!(no_steam_empty.is_choice_disabled(OpenXrRuntimeChoice::SteamXr));
    assert!(!no_steam_empty.is_choice_disabled(OpenXrRuntimeChoice::OpenXr));
    assert_eq!(no_steam_empty.effective_active_or_preferred(), None);
    assert!(no_steam_empty.is_unconfigured_display(true));
    assert!(!no_steam_empty.is_unconfigured_display(false));
    assert!(!no_steam_empty.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr));
    assert!(!no_steam_empty.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert!(!no_steam_empty.is_choice_selected(false, OpenXrRuntimeChoice::SteamXr));
    assert_eq!(no_steam_empty.mismatch_repair_target(true), None);

    // 无 SteamVR 但历史配置曾落盘 SteamXr、磁盘为空：应展示为未配置，不误报修复，但磁盘若已激活 PICO 则修复配置对齐为 OpenXr
    let no_steam_pref_steam_empty = mk(false, false, Some(OpenXrRuntimeChoice::SteamXr), false);
    assert_eq!(
        no_steam_pref_steam_empty.effective_active_or_preferred(),
        None
    );
    assert!(no_steam_pref_steam_empty.is_unconfigured_display(true));
    assert!(!no_steam_pref_steam_empty.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert_eq!(no_steam_pref_steam_empty.mismatch_repair_target(true), None);

    let no_steam_pref_steam_pico_on_disk =
        mk(true, false, Some(OpenXrRuntimeChoice::SteamXr), false);
    assert_eq!(
        no_steam_pref_steam_pico_on_disk.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::OpenXr)
    );
    assert_eq!(
        no_steam_pref_steam_pico_on_disk.mismatch_repair_target(false),
        None
    );

    // 2) 本机有 SteamVR（can_rollback == true），但磁盘为 Monado/缺失，且用户从未显式落盘（preferred_runtime == None）
    let monado_unconfigured = mk(false, false, None, true);
    assert!(!monado_unconfigured.is_choice_disabled(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(monado_unconfigured.effective_active_or_preferred(), None);
    assert!(monado_unconfigured.is_unconfigured_display(true));
    assert!(!monado_unconfigured.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert!(!monado_unconfigured.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr));
    // 离线态回退选中默认 SteamXr
    assert!(monado_unconfigured.is_choice_selected(false, OpenXrRuntimeChoice::SteamXr));
    assert!(!monado_unconfigured.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert!(!monado_unconfigured.is_choice_unchanged(OpenXrRuntimeChoice::OpenXr));
    assert_eq!(monado_unconfigured.mismatch_repair_target(true), None);

    // 3) 用户从未显式落盘（None），但磁盘原本已指向 PICO XR 或 SteamVR
    let unconfigured_pico_disk = mk(true, false, None, false);
    assert_eq!(
        unconfigured_pico_disk.effective_active_or_preferred(),
        Some(OpenXrRuntimeChoice::OpenXr)
    );
    assert!(!unconfigured_pico_disk.is_unconfigured_display(true));
    assert!(unconfigured_pico_disk.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr));
    assert!(!unconfigured_pico_disk.is_choice_unchanged(OpenXrRuntimeChoice::OpenXr));
    assert_eq!(unconfigured_pico_disk.mismatch_repair_target(true), None);

    let unconfigured_steam_disk = mk(false, true, None, true);
    assert_eq!(
        unconfigured_steam_disk.effective_active_or_preferred(),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    assert!(!unconfigured_steam_disk.is_unconfigured_display(true));
    assert!(unconfigured_steam_disk.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert!(!unconfigured_steam_disk.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(unconfigured_steam_disk.mismatch_repair_target(true), None);

    // 4) 已显式配置 OpenXr：一致 vs 磁盘被外部改写失步修复
    let configured_pico_ok = mk(true, false, Some(OpenXrRuntimeChoice::OpenXr), true);
    assert!(configured_pico_ok.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr));
    assert!(configured_pico_ok.is_choice_selected(false, OpenXrRuntimeChoice::OpenXr));
    assert!(configured_pico_ok.is_choice_unchanged(OpenXrRuntimeChoice::OpenXr));
    assert!(!configured_pico_ok.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(configured_pico_ok.mismatch_repair_target(true), None);

    let configured_pico_drifted = mk(false, true, Some(OpenXrRuntimeChoice::OpenXr), true);
    assert!(!configured_pico_drifted.is_choice_unchanged(OpenXrRuntimeChoice::OpenXr));
    assert_eq!(
        configured_pico_drifted.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::OpenXr)
    );

    // 4b) 已配置 OpenXr 且 active_runtime.json 指向 PICO，但本机已装 xrizer 且 openvrpaths.vrpath 尚未指向 xrizer：
    //     允许再次点选 PICO XR 接管并在诊断页暴露重写修复目标
    let pico_xrizer_pending = OpenXrRuntimeActivationView {
        is_pico_active: true,
        preferred_runtime: Some(OpenXrRuntimeChoice::OpenXr),
        xrizer_detected_path: Some("/opt/xrizer".to_owned()),
        is_xrizer_active: false,
        ..OpenXrRuntimeActivationView::default()
    };
    assert!(!pico_xrizer_pending.is_choice_unchanged(OpenXrRuntimeChoice::OpenXr));
    assert_eq!(
        pico_xrizer_pending.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::OpenXr)
    );
    let pico_xrizer_active = OpenXrRuntimeActivationView {
        is_xrizer_active: true,
        ..pico_xrizer_pending
    };
    assert!(pico_xrizer_active.is_choice_unchanged(OpenXrRuntimeChoice::OpenXr));
    assert_eq!(pico_xrizer_active.mismatch_repair_target(true), None);

    // 4c) 已配置 SteamXr 且 active_runtime.json 指向 SteamVR，但 openvrpaths.vrpath 仍残留指向 xrizer：
    //     暴露修复目标并允许重新切回还原
    let steam_xrizer_leftover = OpenXrRuntimeActivationView {
        is_pico_active: false,
        is_steamvr_active: true,
        preferred_runtime: Some(OpenXrRuntimeChoice::SteamXr),
        can_rollback: true,
        xrizer_detected_path: Some("/opt/xrizer".to_owned()),
        is_xrizer_active: true,
        ..OpenXrRuntimeActivationView::default()
    };
    assert!(!steam_xrizer_leftover.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(
        steam_xrizer_leftover.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );

    // 4d) xrizer 已被卸载（xrizer_detected_path = None, is_xrizer_active = false），
    //     但磁盘仍残留 .pico-rs-backup 或接管元数据（has_pending_openvr_restore = true）：
    //     绝不能判为 unchanged，必须继续暴露 SteamXr 还原修复入口
    let steam_uninstalled_pending_restore = OpenXrRuntimeActivationView {
        is_pico_active: false,
        is_steamvr_active: true,
        preferred_runtime: Some(OpenXrRuntimeChoice::SteamXr),
        can_rollback: true,
        xrizer_detected_path: None,
        is_xrizer_active: false,
        has_pending_openvr_restore: true,
        ..OpenXrRuntimeActivationView::default()
    };
    assert!(!steam_uninstalled_pending_restore.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(
        steam_uninstalled_pending_restore.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    assert_eq!(configured_pico_drifted.mismatch_repair_target(false), None);

    // 5) 已显式配置 SteamXr：一致 vs 磁盘被改为 PICO 或 Monado/缺失
    let configured_steam_ok = mk(false, true, Some(OpenXrRuntimeChoice::SteamXr), true);
    assert!(configured_steam_ok.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert!(configured_steam_ok.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(configured_steam_ok.mismatch_repair_target(true), None);

    let configured_steam_drifted_to_pico =
        mk(true, false, Some(OpenXrRuntimeChoice::SteamXr), true);
    assert!(!configured_steam_drifted_to_pico.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(
        configured_steam_drifted_to_pico.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );

    let configured_steam_drifted_to_monado =
        mk(false, false, Some(OpenXrRuntimeChoice::SteamXr), true);
    assert_eq!(
        configured_steam_drifted_to_monado.effective_active_or_preferred(),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    assert!(!configured_steam_drifted_to_monado.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(
        configured_steam_drifted_to_monado.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
}

#[test]
fn stage_b_host_input_capture_ipc_state_and_legacy_compat() {
    use pico_ipc::control::{DaemonStateView, HostInputCaptureStateView, TrackingTelemetryView};

    // 1) HostInputCaptureStateView roundtrip inside DaemonStateView (read-only runtime state only)
    let state = DaemonStateView {
        host_input_capture: HostInputCaptureStateView {
            backend_name: Some("Wayland Layer Shell + Pointer Lock".to_owned()),
        },
        ..DaemonStateView::default()
    };
    let encoded = serde_json::to_string(&state).unwrap();
    let decoded: DaemonStateView = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.host_input_capture, state.host_input_capture);
    assert!(!encoded.contains("\"trigger_edge\""));
    assert!(!encoded.contains("\"active\""));

    // 2) Legacy JSON containing removed `enabled`, `active`, and `trigger_edge` fields deserializes cleanly
    //    and re-serialization omits them.
    let legacy_capture_json = r#"{
        "enabled": false,
        "active": true,
        "backend_name": "Wayland Layer Shell + Pointer Lock",
        "trigger_edge": "manual_only"
    }"#;
    let parsed_capture: HostInputCaptureStateView =
        serde_json::from_str(legacy_capture_json).unwrap();
    assert_eq!(
        parsed_capture.backend_name.as_deref(),
        Some("Wayland Layer Shell + Pointer Lock")
    );
    let reserialized_capture = serde_json::to_string(&parsed_capture).unwrap();
    assert!(!reserialized_capture.contains("enabled"));
    assert!(!reserialized_capture.contains("active"));
    assert!(!reserialized_capture.contains("trigger_edge"));

    // 3) Legacy DaemonStateView JSON without host_input_capture deserializes cleanly to defaults
    let mut raw = serde_json::to_value(DaemonStateView::default()).unwrap();
    raw.as_object_mut().unwrap().remove("host_input_capture");
    let legacy: DaemonStateView = serde_json::from_value(raw).unwrap();
    assert_eq!(
        legacy.host_input_capture,
        HostInputCaptureStateView::default()
    );
    assert!(legacy.host_input_capture.backend_name.is_none());

    // 4) TrackingTelemetryView roundtrip & legacy JSON without aligned_offset_ns/residual_offset_ns
    let mut raw_tracking = serde_json::to_value(TrackingTelemetryView {
        ntp_offset_ns: 142_962_580_948_500,
        aligned_offset_ns: 142_962_580_900_000,
        residual_offset_ns: 48_500,
        clock_synced: true,
        ..TrackingTelemetryView::default()
    })
    .unwrap();
    let rt_tracking: TrackingTelemetryView = serde_json::from_value(raw_tracking.clone()).unwrap();
    assert_eq!(rt_tracking.aligned_offset_ns, 142_962_580_900_000);
    assert_eq!(rt_tracking.residual_offset_ns, 48_500);

    raw_tracking
        .as_object_mut()
        .unwrap()
        .remove("aligned_offset_ns");
    raw_tracking
        .as_object_mut()
        .unwrap()
        .remove("residual_offset_ns");
    let legacy_tracking: TrackingTelemetryView = serde_json::from_value(raw_tracking).unwrap();
    assert_eq!(legacy_tracking.aligned_offset_ns, 0);
    assert_eq!(legacy_tracking.residual_offset_ns, 0);
    assert_eq!(legacy_tracking.ntp_offset_ns, 142_962_580_948_500);
}

#[test]
fn stage_c_virtual_display_ipc_state_roundtrip_and_legacy_compat() {
    use pico_ipc::control::{DaemonStateView, VirtualDisplayStateView};

    let state = DaemonStateView {
        virtual_display: VirtualDisplayStateView {
            available: true,
            backend_name: Some("XDG ScreenCast Portal (Virtual)".to_owned()),
        },
        ..DaemonStateView::default()
    };
    let encoded = serde_json::to_string(&state).unwrap();
    let decoded: DaemonStateView = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.virtual_display, state.virtual_display);
    assert!(decoded.virtual_display.available);
    assert!(!encoded.contains("\"active_count\""));

    // Unsupported environment defaults honestly
    let unsupported = DaemonStateView::default();
    assert!(!unsupported.virtual_display.available);
    assert!(unsupported.virtual_display.backend_name.is_none());

    // Legacy DaemonStateView JSON without virtual_display field deserializes cleanly to defaults
    let mut raw = serde_json::to_value(DaemonStateView::default()).unwrap();
    raw.as_object_mut().unwrap().remove("virtual_display");
    let legacy: DaemonStateView = serde_json::from_value(raw).unwrap();
    assert_eq!(legacy.virtual_display, VirtualDisplayStateView::default());
    assert!(!legacy.virtual_display.available);
    assert!(legacy.virtual_display.backend_name.is_none());
}
