use pico_gui::state::{
    HostCapabilityGates, SettingsFormState, VstColorPickerSession, is_active_session_dp_vr,
};
use pico_ipc::control::{
    AudioOutputMode, AuthorizedSessionView, COLOR_MODE_NONE_LINKED_UI_GAMMA, ColorMode,
    ConnectionStateView, ControlCommand, DaemonStateView, DesktopPortalCapabilities,
    DirectDisplayCapabilities, FaceTrackingPreset, HostCapabilities, StreamingSettings, UiLocale,
    VstChromaKey, clamp_desktop_mipmap_bias, controller_sensitivity_ui_to_wire, gamma_ui_to_wire,
    sharpen_ui_pct_to_wire,
};

#[test]
fn settings_19_groups_lossless_dev_flags_and_ipc_validation_conversion() {
    let mut initial = DaemonStateView::default();
    initial.streaming_settings.developer_mode = true;
    initial.streaming_settings.alpha_enabled = true;
    initial.streaming_settings.depth_enabled = true;

    let mut form = SettingsFormState::from_daemon_state(&initial);
    assert!(!form.has_pending_sync());

    // 验证 developer_mode / alpha_enabled / depth_enabled 无损保留与编辑
    let dev_off_cmd = form
        .apply_streaming_immediate(|s| s.developer_mode = false)
        .unwrap()
        .expect("关闭 developer_mode 应产出更新命令");
    assert!(matches!(
        dev_off_cmd,
        ControlCommand::UpdateStreamingSettings(ref s)
            if !s.developer_mode && s.alpha_enabled && s.depth_enabled
    ));
    assert!(
        form.draft_streaming.alpha_enabled,
        "关闭 developer_mode 绝不能抹掉 alpha_enabled"
    );
    assert!(
        form.draft_streaming.depth_enabled,
        "关闭 developer_mode 绝不能抹掉 depth_enabled"
    );

    // 在 developer_mode=false 时仍可独立编辑子开关并无损提交
    form.apply_streaming_immediate(|s| s.depth_enabled = false)
        .unwrap();
    assert!(form.draft_streaming.alpha_enabled);
    assert!(!form.draft_streaming.depth_enabled);

    form.apply_streaming_immediate(|s| s.developer_mode = true)
        .unwrap();
    assert!(form.draft_streaming.developer_mode);
    assert!(form.draft_streaming.alpha_enabled);
    assert!(!form.draft_streaming.depth_enabled);

    // 验证全部数值校验与换算 100% 复用 pico-ipc 导出函数
    assert_eq!(
        form.set_desktop_sharpen_pct(99).unwrap(),
        sharpen_ui_pct_to_wire(99).unwrap()
    );
    assert_eq!(
        form.set_desktop_sharpen_pct(41).unwrap(),
        sharpen_ui_pct_to_wire(41).unwrap()
    );
    assert!(form.set_desktop_sharpen_pct(101).is_err());

    assert_eq!(
        form.set_desktop_mipmap_bias(-2.5).unwrap(),
        clamp_desktop_mipmap_bias(-2.5).unwrap()
    );
    assert!(form.set_desktop_mipmap_bias(f64::NAN).is_err());

    assert_eq!(
        form.set_game_sharpen_pct(30).unwrap(),
        sharpen_ui_pct_to_wire(30).unwrap()
    );
    assert!(form.set_game_sharpen_pct(120).is_err());

    assert_eq!(
        form.set_game_gamma_ui(1.16, false).unwrap(),
        gamma_ui_to_wire(1.16, false).unwrap()
    );
    assert_eq!(
        form.set_game_gamma_ui(1.16, true).unwrap(),
        gamma_ui_to_wire(1.16, true).unwrap()
    );
    assert!(form.set_game_gamma_ui(1.80, false).is_err());
    assert!(form.set_game_gamma_ui(0.40, false).is_err());

    // ColorMode::None 自动联动 COLOR_MODE_NONE_LINKED_UI_GAMMA
    form.apply_streaming_immediate(|s| {
        s.game_color_mode = ColorMode::None;
        s.game_gamma_ui = COLOR_MODE_NONE_LINKED_UI_GAMMA;
    })
    .unwrap();
    assert_eq!(
        form.draft_streaming.game_gamma_ui,
        COLOR_MODE_NONE_LINKED_UI_GAMMA
    );

    assert_eq!(
        form.set_controller_sensitivity_pct(74).unwrap(),
        controller_sensitivity_ui_to_wire(74).unwrap()
    );
    assert!(form.set_controller_sensitivity_pct(101).is_err());

    // 覆盖其余全部开关与枚举，并验证 VST 10 字段色彩抠像校验（拦截非法输入）
    assert!(
        form.apply_streaming_immediate(|s| {
            s.vst_chroma_key = Some(VstChromaKey {
                enabled: true,
                similarity: 0.95,
                ..VstChromaKey::default()
            });
        })
        .is_err(),
        "超出 0..=0.6 的 similarity 必须被拦截"
    );
    assert!(
        form.apply_streaming_immediate(|s| {
            s.vst_chroma_key = Some(VstChromaKey {
                enabled: true,
                smoothness: 0.0,
                ..VstChromaKey::default()
            });
        })
        .is_err(),
        "低于 0.0001 的 smoothness 必须被拦截"
    );
    assert!(
        form.apply_streaming_immediate(|s| {
            s.vst_chroma_key = Some(VstChromaKey {
                enabled: true,
                key_color: [1.5, 0.0, 0.0],
                ..VstChromaKey::default()
            });
        })
        .is_err(),
        "超出 [0,1] 的 key_color 必须被拦截"
    );

    // 验证 VST 拾色器历史颜色压入队首并最多截断为 10 条
    let mut picker = VstColorPickerSession::open(Some(&VstChromaKey {
        enabled: true,
        similarity: 0.35,
        smoothness: 0.12,
        spill: 0.25,
        saturation_guard: 0.3,
        sv_weight: 0.6,
        transparency: 0.85,
        ..VstChromaKey::default()
    }));
    for i in 0..12u8 {
        picker.set_rgb_u8(i * 20, 255 - i * 15, (i * 11) % 255);
        let committed = picker.confirm_commit().unwrap();
        picker = VstColorPickerSession::open(Some(&committed));
    }
    let committed_final = picker.confirm_commit().unwrap();
    assert!(committed_final.history_colors.len() <= 10);

    let streaming_cmd = form
        .apply_streaming_immediate(|s| {
            s.desktop_clipboard = true;
            s.game_performance_panel = true;
            s.game_asw = true;
            s.game_super_resolution = true;
            s.game_hand_tracking = true;
            s.game_face_tracking = FaceTrackingPreset::VrcftCompat;
            s.game_auto_bitrate = false;
            s.audio_desktop_spatial_enabled = false;
            s.audio_mic_enabled = false;
            s.audio_output = AudioOutputMode::Hmd;
            s.vst_chroma_key = Some(committed_final);
        })
        .unwrap()
        .expect("合法串流修改应生成 UpdateStreamingSettings 控制命令");
    assert!(matches!(
        streaming_cmd,
        ControlCommand::UpdateStreamingSettings(_)
    ));

    // 同步编辑宿主连接策略
    let policy_cmd = form
        .apply_policy_immediate(|p| {
            p.confirm_wireless_connect = false;
            p.auto_connect = true;
            p.auto_km_reverse_control = true;
        })
        .expect("合法策略修改应生成 UpdateConnectPolicy 控制命令");
    assert!(matches!(
        policy_cmd,
        ControlCommand::UpdateConnectPolicy {
            confirm_wireless_connect: false,
            auto_connect: true,
            auto_km_reverse_control: true,
        }
    ));

    // 后台新快照到达时：存在挂起防抖写请求时不覆盖草稿；无挂起同步时自动刷新为后台最新值
    let seq = form.schedule_debounced_streaming();
    let mut remote_state = DaemonStateView::default();
    remote_state.streaming_settings.game_sharpen_pct = 55;
    form.sync_from_daemon(&remote_state);
    assert_eq!(form.draft_streaming.game_sharpen_pct, 30);
    let _ = form.consume_debounced_streaming(seq);
    assert!(!form.has_pending_sync());
    form.sync_from_daemon(&remote_state);
    assert_eq!(form.draft_streaming.game_sharpen_pct, 55);

    // 人为制造非法草稿验证 consume_debounced_streaming 兜底拦截
    form.draft_streaming = StreamingSettings {
        game_sharpen_pct: 200,
        vst_chroma_key: Some(VstChromaKey::default()),
        ..StreamingSettings::default()
    };
    let bad_seq = form.schedule_debounced_streaming();
    assert!(form.consume_debounced_streaming(bad_seq).is_err());
    assert!(form.validation_error.is_some());
}

#[test]
fn host_capabilities_dynamic_gating_adapts_without_hardcoding() {
    // 默认空能力：设置页依赖宿主的 3 项门控全部置灰且带对应语言原因
    for locale in [UiLocale::ZhCn, UiLocale::En] {
        let empty_gates =
            HostCapabilityGates::from_capabilities_for_locale(&HostCapabilities::default(), locale);
        assert!(!empty_gates.clipboard_sync.available);
        assert!(empty_gates.clipboard_sync.disabled_reason.is_some());
        assert!(!empty_gates.audio_pipeline.available);
        assert!(empty_gates.audio_pipeline.disabled_reason.is_some());
        assert!(!empty_gates.host_input_capture.available);
        assert!(empty_gates.host_input_capture.disabled_reason.is_some());
    }

    // 部分探测能力：开放剪贴板与音频，保持键鼠捕获禁用
    let partial_caps = HostCapabilities {
        desktop_portal: DesktopPortalCapabilities {
            screencast_monitor_source: true,
            evdev_input_capture: false,
            pipewire_audio: true,
            wayland_clipboard: true,
            ..DesktopPortalCapabilities::default()
        },
        direct_display: DirectDisplayCapabilities {
            wayland_drm_lease_available: true,
            leasable_connector_count: 1,
        },
        ..HostCapabilities::default()
    };
    let partial_gates =
        HostCapabilityGates::from_capabilities_for_locale(&partial_caps, UiLocale::ZhCn);
    assert!(partial_gates.clipboard_sync.available);
    assert!(partial_gates.audio_pipeline.available);
    assert!(!partial_gates.host_input_capture.available);
    assert!(partial_gates.host_input_capture.disabled_reason.is_some());
    assert!(partial_caps.desktop_portal.screencast_monitor_source);
    assert!(
        partial_caps.direct_display.wayland_drm_lease_available
            && partial_caps.direct_display.leasable_connector_count > 0
    );

    // Linux evdev 输入设备读权限就绪后开放 host_input_capture
    let wayland_native_caps = HostCapabilities {
        desktop_portal: DesktopPortalCapabilities {
            wayland_image_copy_capture: true,
            wayland_virtual_pointer: true,
            wayland_virtual_keyboard: true,
            evdev_input_capture: true,
            uinput_writable: true,
            screencast_virtual_source: false,
            compositor_virtual_output_ipc: false,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    let wayland_gates =
        HostCapabilityGates::from_capabilities_for_locale(&wayland_native_caps, UiLocale::ZhCn);
    assert!(wayland_gates.host_input_capture.available);
    assert!(wayland_gates.host_input_capture.disabled_reason.is_none());
    assert!(
        wayland_native_caps
            .desktop_portal
            .supports_desktop_input_injection()
    );
    assert!(
        !wayland_native_caps
            .desktop_portal
            .supports_virtual_display()
    );
}

#[test]
fn settings_gamma_wire_preview_tracks_active_session_dp_vr_not_host_drm_lease_capability() {
    let caps_with_drm_lease = HostCapabilities {
        direct_display: DirectDisplayCapabilities {
            wayland_drm_lease_available: true,
            leasable_connector_count: 2,
        },
        ..HostCapabilities::default()
    };

    // 1) 宿主机具备 DRM Lease 能力但当前未连接：必须按无线串流 0.9 * ui 换算
    let disconnected = DaemonStateView {
        connection_state: ConnectionStateView::Disconnected,
        host_capabilities: caps_with_drm_lease.clone(),
        ..DaemonStateView::default()
    };
    assert!(
        disconnected
            .host_capabilities
            .direct_display
            .wayland_drm_lease_available
    );
    assert!(!is_active_session_dp_vr(&disconnected));

    let mut form = SettingsFormState::from_daemon_state(&disconnected);
    assert_eq!(
        form.set_game_gamma_ui(1.20, is_active_session_dp_vr(&disconnected))
            .unwrap(),
        gamma_ui_to_wire(1.20, false).unwrap()
    );

    // 2) 宿主机具备 DRM Lease 能力且当前为无线已授权会话（is_dp_vr = false）：仍按无线 0.9 * ui 换算
    let wireless_authorized = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO 4 Ultra".to_owned(),
            peer_ip: "192.168.51.20".to_owned(),
            hmd_battery_percent: Some(90),
            left_controller_battery_percent: None,
            right_controller_battery_percent: None,
            is_dp_vr: false,
        }),
        host_capabilities: caps_with_drm_lease.clone(),
        ..DaemonStateView::default()
    };
    assert!(!is_active_session_dp_vr(&wireless_authorized));
    assert_eq!(
        form.set_game_gamma_ui(1.20, is_active_session_dp_vr(&wireless_authorized))
            .unwrap(),
        gamma_ui_to_wire(1.20, false).unwrap()
    );

    // 3) 仅当当前活跃会话真实处于有线 DP-VR（is_dp_vr = true）时，才按 1.0 * ui 换算
    let dp_vr_authorized = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO Space Pro".to_owned(),
            peer_ip: "127.0.0.1".to_owned(),
            hmd_battery_percent: Some(100),
            left_controller_battery_percent: None,
            right_controller_battery_percent: None,
            is_dp_vr: true,
        }),
        host_capabilities: caps_with_drm_lease,
        ..DaemonStateView::default()
    };
    assert!(is_active_session_dp_vr(&dp_vr_authorized));
    assert_eq!(
        form.set_game_gamma_ui(1.20, is_active_session_dp_vr(&dp_vr_authorized))
            .unwrap(),
        gamma_ui_to_wire(1.20, true).unwrap()
    );
}
