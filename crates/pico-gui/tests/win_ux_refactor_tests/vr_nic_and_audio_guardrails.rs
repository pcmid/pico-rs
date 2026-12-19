use std::fs;

use pico_gui::i18n::{self, VrCodecDisabledReason};
use pico_gui::state::{
    SettingsFormState, is_vr_codec_supported, should_clear_log_subscription_notice_on_reconnect,
    vr_codec_disabled_reason_for_locale, vr_codec_disabled_reason_kind,
};
use pico_ipc::control::{
    ControlCommand, DaemonStateView, HostCapabilities, OpenXrRuntimeActivationView,
    OpenXrRuntimeChoice, UiLocale, VideoAndMemoryCapabilities, VideoCodecCapability,
    VideoEncoderBackendKind, VrCodecPreference,
};

use super::harness::{contains_cjk, read_module_sources, read_ui_mod_sources};

// =============================================================================
// 8. 审查第 1 轮 VR 编码门控 + OpenXR 单一状态源幂等拦截 + 语言单一状态源回归测试
// =============================================================================

#[test]
fn review_r1_vr_codec_gating_openxr_noop_language_sync_and_reconnect_log_notice_clear() {
    // 1) VR 编码方式按 Vulkan Video supported_codecs 真实能力置灰 + AV1 始终置灰 + 区分原因
    // (a) 初始空能力（异步探测未完成）：严禁放开 AV1 与未经证实的 HEVC 10-bit
    let empty_caps = HostCapabilities::default();
    for codec in VrCodecPreference::ALL {
        assert!(
            !is_vr_codec_supported(&empty_caps, codec),
            "empty/unprobed caps must not enable {codec:?}"
        );
    }
    assert_eq!(
        vr_codec_disabled_reason_kind(&empty_caps, VrCodecPreference::Av1),
        Some(VrCodecDisabledReason::Av1PipelineNotIntegrated)
    );
    assert_eq!(
        vr_codec_disabled_reason_kind(&empty_caps, VrCodecPreference::Hevc10Bit),
        Some(VrCodecDisabledReason::CapabilitiesPendingOrUnavailable)
    );

    // (b) Vulkan Video 仅支持 H264/HEVC 8-bit 时：HEVC 10-bit 与 AV1 均置灰并给出准确原因
    let vulkan_8bit_caps = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    assert!(is_vr_codec_supported(
        &vulkan_8bit_caps,
        VrCodecPreference::Avc
    ));
    assert!(is_vr_codec_supported(
        &vulkan_8bit_caps,
        VrCodecPreference::Hevc
    ));
    assert!(!is_vr_codec_supported(
        &vulkan_8bit_caps,
        VrCodecPreference::Hevc10Bit
    ));
    assert!(!is_vr_codec_supported(
        &vulkan_8bit_caps,
        VrCodecPreference::Av1
    ));
    assert_eq!(
        vr_codec_disabled_reason_kind(&vulkan_8bit_caps, VrCodecPreference::Hevc10Bit),
        Some(VrCodecDisabledReason::GpuUnsupported(
            VrCodecPreference::Hevc10Bit
        ))
    );
    assert_eq!(
        vr_codec_disabled_reason_kind(&vulkan_8bit_caps, VrCodecPreference::Av1),
        Some(VrCodecDisabledReason::Av1PipelineNotIntegrated)
    );
    let av1_en_pipeline = vr_codec_disabled_reason_for_locale(
        &vulkan_8bit_caps,
        VrCodecPreference::Av1,
        UiLocale::En,
    )
    .unwrap();
    assert!(!contains_cjk(av1_en_pipeline));

    // (c) Vulkan Video 具备 H264/HEVC/10-bit 时：10-bit 开放，AV1 仍固定返回 Av1PipelineNotIntegrated
    let full_vulkan_caps = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![
                VideoCodecCapability::H264,
                VideoCodecCapability::Hevc,
                VideoCodecCapability::Hevc10Bit,
            ],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    assert!(is_vr_codec_supported(
        &full_vulkan_caps,
        VrCodecPreference::Hevc10Bit
    ));
    assert!(!is_vr_codec_supported(
        &full_vulkan_caps,
        VrCodecPreference::Av1
    ));
    assert_eq!(
        vr_codec_disabled_reason_kind(&full_vulkan_caps, VrCodecPreference::Av1),
        Some(VrCodecDisabledReason::Av1PipelineNotIntegrated)
    );

    // (d) 无 Vulkan Video 编码后端但存在非空探测记录时，未支持编码返回 VulkanVideoBackendUnavailable
    let no_vulkan_backend_caps = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: Vec::new(),
            supported_codecs: vec![VideoCodecCapability::H264],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    assert_eq!(
        vr_codec_disabled_reason_kind(&no_vulkan_backend_caps, VrCodecPreference::Hevc),
        Some(VrCodecDisabledReason::VulkanVideoBackendUnavailable)
    );
    assert_eq!(
        vr_codec_disabled_reason_kind(&no_vulkan_backend_caps, VrCodecPreference::Av1),
        Some(VrCodecDisabledReason::Av1PipelineNotIntegrated)
    );

    // 2) OpenXrRuntimeActivationView::is_choice_unchanged 单一状态源幂等判定：
    //    仅当 preferred_runtime 已等于目标且磁盘 active_runtime.json 真实指向对应清单时才视为无变化；
    //    若磁盘缺失或指向第三方（如 Monado），点击 SteamVR 绝不可被静默吞掉
    let make_oxr = |preferred_runtime: Option<OpenXrRuntimeChoice>,
                    is_pico_active: bool,
                    is_steamvr_active: bool| OpenXrRuntimeActivationView {
        is_pico_active,
        is_steamvr_active,
        preferred_runtime,
        active_manifest_path: None,
        can_rollback: true,
        last_error: None,
        ..OpenXrRuntimeActivationView::default()
    };
    assert!(
        make_oxr(Some(OpenXrRuntimeChoice::OpenXr), true, false)
            .is_choice_unchanged(OpenXrRuntimeChoice::OpenXr)
    );
    assert!(
        make_oxr(Some(OpenXrRuntimeChoice::SteamXr), false, true)
            .is_choice_unchanged(OpenXrRuntimeChoice::SteamXr)
    );
    assert!(
        !make_oxr(Some(OpenXrRuntimeChoice::SteamXr), false, false)
            .is_choice_unchanged(OpenXrRuntimeChoice::SteamXr),
        "SteamVR choice must NOT be dropped as unchanged when disk active_runtime.json is absent or points to a 3rd-party runtime"
    );
    assert!(
        !make_oxr(None, false, true).is_choice_unchanged(OpenXrRuntimeChoice::SteamXr),
        "Unconfigured preferred_runtime=None must allow explicit user persistence"
    );
    assert!(
        !make_oxr(Some(OpenXrRuntimeChoice::SteamXr), false, true)
            .is_choice_unchanged(OpenXrRuntimeChoice::OpenXr)
    );
    assert!(
        !make_oxr(Some(OpenXrRuntimeChoice::OpenXr), true, false)
            .is_choice_unchanged(OpenXrRuntimeChoice::SteamXr)
    );
    // 偏好与磁盘 active_runtime.json 状态失步时允许重新触发修复
    assert!(
        !make_oxr(Some(OpenXrRuntimeChoice::OpenXr), false, false)
            .is_choice_unchanged(OpenXrRuntimeChoice::OpenXr)
    );
    assert!(
        !make_oxr(Some(OpenXrRuntimeChoice::SteamXr), true, false)
            .is_choice_unchanged(OpenXrRuntimeChoice::SteamXr)
    );

    // 3) 语言单一状态源源码护栏：彻底消除 UiLanguageSyncTracker 与 gui.json 语言双写反向覆盖
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let prefs_src = fs::read_to_string(manifest_dir.join("src/prefs.rs")).unwrap();
    let state_src = read_module_sources(manifest_dir, "src/state.rs", "src/state");
    let ui_mod_src = read_ui_mod_sources(manifest_dir);
    assert!(!prefs_src.contains("set_language"));
    assert!(!prefs_src.contains("UiLanguagePreference"));
    assert!(!state_src.contains("UiLanguageSyncTracker"));
    assert!(!ui_mod_src.contains("UiLanguageSyncTracker"));
    assert!(ui_mod_src.contains("pub fn current_language_pref(&self) -> UiLanguagePreference"));
    assert!(ui_mod_src.contains("pub fn current_locale(&self) -> UiLocale"));

    // 4) P2: 后台重连成功（false -> true）时清除离线遗留的 log_subscription_notice
    assert!(should_clear_log_subscription_notice_on_reconnect(
        false, true
    ));
    assert!(!should_clear_log_subscription_notice_on_reconnect(
        false, false
    ));
    assert!(!should_clear_log_subscription_notice_on_reconnect(
        true, true
    ));
    assert!(!should_clear_log_subscription_notice_on_reconnect(
        true, false
    ));
}

#[test]
fn qa_round1_local_nic_sorting_dp_en_label_vst_tracks_and_layout_guardrails() {
    use pico_gui::i18n::{TextKey, tr};
    use pico_gui::state::{
        LocalIpv4Interface, local_interface_priority_tier, sort_local_ipv4_interfaces,
    };
    use pico_gui::ui::vst_color_picker::{
        normalize_track_ratio, track_ratio_to_hue_deg, track_ratio_to_transparency_pct,
    };
    use pico_ipc::control::UiLocale;
    use std::fs;
    use std::path::Path;

    // 1) 网卡优先级排序：物理无线 > 物理有线 > 其他常规 > 虚拟网桥与隧道沉底
    let mut nics = vec![
        LocalIpv4Interface {
            iface_name: "br-a1ad49de3639".to_owned(),
            ipv4: "172.18.0.1".to_owned(),
            is_wireless: false,
        },
        LocalIpv4Interface {
            iface_name: "br-c2d0a3dd6ebd".to_owned(),
            ipv4: "172.19.0.1".to_owned(),
            is_wireless: false,
        },
        LocalIpv4Interface {
            iface_name: "docker0".to_owned(),
            ipv4: "172.17.0.1".to_owned(),
            is_wireless: false,
        },
        LocalIpv4Interface {
            iface_name: "eno0".to_owned(),
            ipv4: "192.168.1.20".to_owned(),
            is_wireless: false,
        },
        LocalIpv4Interface {
            iface_name: "wlan0".to_owned(),
            ipv4: "192.168.1.35".to_owned(),
            is_wireless: true,
        },
        LocalIpv4Interface {
            iface_name: "tailscale0".to_owned(),
            ipv4: "100.64.0.10".to_owned(),
            is_wireless: false,
        },
    ];
    sort_local_ipv4_interfaces(&mut nics);
    let ordered: Vec<&str> = nics.iter().map(|i| i.iface_name.as_str()).collect();
    assert_eq!(
        ordered,
        vec![
            "wlan0",
            "eno0",
            "br-a1ad49de3639",
            "br-c2d0a3dd6ebd",
            "docker0",
            "tailscale0",
        ]
    );

    // 验证所有常见容器/网桥/隧道前缀均降权到最低优先级，物理无线/有线在前
    assert_eq!(local_interface_priority_tier("wlp4s0", false), 0);
    assert_eq!(local_interface_priority_tier("wlan0", true), 0);
    assert_eq!(local_interface_priority_tier("enp3s0", false), 1);
    assert_eq!(local_interface_priority_tier("eth0", false), 1);
    assert_eq!(local_interface_priority_tier("usb0", false), 2);
    for virtual_if in [
        "br-a1ad49de3639",
        "docker0",
        "veth1234",
        "virbr0",
        "podman0",
        "cni0",
        "flannel.1",
        "cali9876",
        "lxcbr0",
        "tun0",
        "tap0",
        "wg0",
        "tailscale0",
        "utun3",
        "vmnet8",
        "vboxnet0",
    ] {
        assert_eq!(
            local_interface_priority_tier(virtual_if, false),
            3,
            "virtual/bridge/tunnel interface {virtual_if} must be demoted to lowest tier"
        );
    }

    // 2) 英文等待连接页中间 200px 卡片标题为简洁的 "DP Connection" 且零 CJK
    let dp_en = tr(UiLocale::En, TextKey::DpConnectTitle);
    assert_eq!(dp_en, "DP Connection");
    assert!(
        !dp_en
            .chars()
            .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))
    );
    assert!(!tr(UiLocale::ZhCn, TextKey::DpConnectTitle).is_empty());

    // 3) VST 自绘色相/透明度渐变滑轨坐标归一化与值映射
    assert_eq!(normalize_track_ratio(50.0, 100.0, 200.0), 0.0);
    assert_eq!(normalize_track_ratio(100.0, 100.0, 200.0), 0.0);
    assert!((normalize_track_ratio(200.0, 100.0, 200.0) - 0.5).abs() < 1e-6);
    assert_eq!(normalize_track_ratio(300.0, 100.0, 200.0), 1.0);
    assert_eq!(normalize_track_ratio(400.0, 100.0, 200.0), 1.0);
    assert_eq!(normalize_track_ratio(150.0, 100.0, 0.0), 0.0);
    assert_eq!(normalize_track_ratio(f32::NAN, 100.0, 200.0), 0.0);
    assert_eq!(track_ratio_to_hue_deg(0.0), 0.0);
    assert_eq!(track_ratio_to_hue_deg(0.5), 180.0);
    assert_eq!(track_ratio_to_hue_deg(1.0), 359.0);
    assert_eq!(track_ratio_to_transparency_pct(0.0), 0.0);
    assert_eq!(track_ratio_to_transparency_pct(0.5), 50.0);
    assert_eq!(track_ratio_to_transparency_pct(1.0), 100.0);

    // 4) 源码护栏：确认 VST H/T 不再使用会画黑色实条遮挡渐变的 Slider、SV 圆环脱离 overflow_hidden、
    //    main-page-body 不再外层滚动、弹窗高度封顶内滚、Esc 根焦点追踪就位
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let vst_src = fs::read_to_string(manifest_dir.join("src/ui/vst_color_picker.rs")).unwrap();
    assert!(!vst_src.contains("vst_hue_slider"));
    assert!(!vst_src.contains("vst_transparency_slider"));
    assert!(vst_src.contains("vst-sv-canvas-wrapper"));
    assert!(vst_src.contains("vst-sv-marker"));
    assert!(vst_src.contains("vst-hue-track"));
    assert!(vst_src.contains("vst-transparency-track"));

    let mod_src = read_ui_mod_sources(manifest_dir);
    assert!(mod_src.contains("blocking_shutdown_agent_with_timeout"));
    assert!(mod_src.contains(".track_focus(&self.root_focus_handle)"));
    assert!(mod_src.contains("intercept_keystrokes"));
    let render_fn = mod_src
        .split("impl Render for ControlPanelView")
        .nth(1)
        .expect("Render impl for ControlPanelView must exist");
    assert!(
        !render_fn.contains(".overflow_y_scrollbar()"),
        "outer main-page-body must not scroll so top segmented bars remain sticky"
    );

    let modal_src = read_module_sources(
        manifest_dir,
        "src/ui/confirm_modal.rs",
        "src/ui/confirm_modal",
    );
    assert!(modal_src.contains(".max_h(px(520.))"));
    assert!(modal_src.contains("local-ip-list-scroll"));
    assert!(modal_src.contains(".max_h(px(260.))"));
}

#[test]
fn audio_mic_volume_state_clamping_honest_disabled_controls_and_abr_bilingual_copy() {
    use std::path::Path;

    // 1) 麦克风音量默认 50、越界钳制、重置音频联动与 IPC 下发命令
    let mut form = SettingsFormState::from_daemon_state(&DaemonStateView::default());
    assert_eq!(form.draft_streaming.audio_mic_volume_pct, 50);
    assert!(form.is_audio_default());

    assert_eq!(form.set_audio_mic_volume_pct(180), 100);
    assert_eq!(form.draft_streaming.audio_mic_volume_pct, 100);
    assert!(!form.is_audio_default());

    let seq = form.schedule_debounced_streaming();
    let cmd = form
        .consume_debounced_streaming(seq)
        .unwrap()
        .expect("麦克风音量变更防抖到期应产出 UpdateStreamingSettings");
    match &cmd {
        ControlCommand::UpdateStreamingSettings(s) => {
            assert_eq!(s.audio_mic_volume_pct, 100);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    assert_eq!(form.set_audio_mic_volume_pct(0), 0);
    assert_eq!(form.draft_streaming.audio_mic_volume_pct, 0);
    assert!(!form.is_audio_default());
    form.finish_streaming_write_ok(form.draft_streaming.clone());

    let reset_cmd = form.reset_audio_defaults().unwrap();
    assert!(matches!(
        reset_cmd,
        Some(ControlCommand::UpdateStreamingSettings(ref s)) if s.audio_mic_volume_pct == 50
    ));
    assert_eq!(form.draft_streaming.audio_mic_volume_pct, 50);
    assert!(form.is_audio_default());

    // 2) 中英文 ABR 遥测文案完备性与英文零 CJK
    for (enabled, active, qos) in [
        (false, false, 0.0),
        (true, false, 0.95),
        (true, true, 0.0),
        (true, true, 0.78),
    ] {
        let zh = i18n::format_abr_status_summary(UiLocale::ZhCn, enabled, active, qos);
        let en = i18n::format_abr_status_summary(UiLocale::En, enabled, active, qos);
        assert!(!zh.trim().is_empty());
        assert!(!en.trim().is_empty());
        assert!(!contains_cjk(&en), "En ABR summary contains CJK: {en}");
    }

    // 3) 源码护栏：麦克风音量滑块正式解除硬置灰并接入事件订阅，未实现项保持诚实置灰
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let settings_src = read_module_sources(
        manifest_dir,
        "src/ui/settings_view.rs",
        "src/ui/settings_view",
    );
    assert!(
        settings_src.contains("let mic_vol_disabled = audio_disabled || !s.audio_mic_enabled;")
    );
    assert!(settings_src.contains(".disabled(mic_vol_disabled)"));
    assert!(settings_src.contains("AudioMicDenoiseDisabledSub"));
    assert!(settings_src.contains("AudioAutoSwitchMicDisabledSub"));
    assert!(settings_src.contains("sw-audio-mic-denoise"));
    assert!(settings_src.contains("sw-audio-auto-mic"));

    let mod_src = read_ui_mod_sources(manifest_dir);
    assert!(mod_src.contains("&audio_mic_vol_slider,"));
    assert!(mod_src.contains("set_audio_mic_volume_pct(pct)"));

    let tracking_src = fs::read_to_string(manifest_dir.join("src/ui/tracking_view.rs")).unwrap();
    assert!(tracking_src.contains("MetricTargetBitrate"));
    assert!(tracking_src.contains("MetricAutoBitrateStatus"));
    assert!(tracking_src.contains("AbrBadgeActive"));
}
