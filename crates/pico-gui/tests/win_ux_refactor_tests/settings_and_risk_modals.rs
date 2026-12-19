use std::fs;
use std::os::unix::fs::PermissionsExt;

use pico_gui::lifecycle::{
    DEFAULT_WINDOW_HEIGHT_PX, DEFAULT_WINDOW_WIDTH_PX, MIN_WINDOW_HEIGHT_PX, MIN_WINDOW_WIDTH_PX,
};
use pico_gui::prefs::GuiPreferencesStore;
use pico_gui::state::{
    BitrateWarningOutcome, CloseWindowDecision, SettingsFormState, ULTRA_BITRATE_COUNTDOWN_SECS,
    UiModalState, VstColorPickerSession, decide_window_close_action, format_bitrate_kbps,
    is_vr_codec_supported,
};
use pico_ipc::control::{
    ActiveStreamingMode, AudioOutputMode, AuthorizedSessionView, COLOR_MODE_NONE_LINKED_UI_GAMMA,
    ColorMode, ConnectionStateView, ControlCommand, DaemonStateView, HostCapabilities,
    OpenXrRuntimeActivationView, StreamingTelemetryView, VideoAndMemoryCapabilities,
    VideoCodecCapability, VrCodecPreference, VrResolutionPreset, VstChromaKey,
};

// =============================================================================
// 3. 即改即发 + 防抖下发状态机 + 按组默认值检测与重置确认状态机测试
// =============================================================================

#[test]
fn settings_immediate_apply_debounced_sliders_and_group_reset_state_machine() {
    let initial = DaemonStateView::default();
    let mut form = SettingsFormState::from_daemon_state(&initial);
    assert!(form.is_game_display_default());
    assert!(form.is_audio_default());
    assert!(!form.has_pending_sync());

    // 1) Switch / Popover 即改即发：直接产生 ControlCommand::UpdateStreamingSettings
    let cmd = form
        .apply_streaming_immediate(|s| s.game_asw = true)
        .unwrap()
        .expect("开关变更应立即产出下发命令");
    assert!(matches!(cmd, ControlCommand::UpdateStreamingSettings(ref s) if s.game_asw));
    assert!(!form.is_game_display_default());

    // 模拟下发完成
    form.begin_write();
    assert!(form.has_pending_sync());
    form.finish_streaming_write_ok(form.draft_streaming.clone());
    assert!(!form.has_pending_sync());

    // 幂等变更（未偏离已提交值）不产出多余命令
    assert!(
        form.apply_streaming_immediate(|s| s.game_asw = true)
            .unwrap()
            .is_none()
    );

    // 2) 连续滑块防抖：多次快速拖动只保留最新序号，过期序号返回 None
    form.set_game_sharpen_pct(60).unwrap();
    let seq1 = form.schedule_debounced_streaming();
    form.set_game_sharpen_pct(42).unwrap();
    let seq2 = form.schedule_debounced_streaming();
    assert!(seq2 > seq1);
    assert!(form.has_pending_sync());

    assert!(
        form.consume_debounced_streaming(seq1).unwrap().is_none(),
        "过期防抖序号必须被忽略，防止回发旧滑块值"
    );
    let debounced_cmd = form
        .consume_debounced_streaming(seq2)
        .unwrap()
        .expect("最新防抖序号到期必须产出单次下发命令");
    assert!(
        matches!(debounced_cmd, ControlCommand::UpdateStreamingSettings(ref s) if s.game_sharpen_pct == 42)
    );
    form.begin_write();
    form.finish_streaming_write_ok(form.draft_streaming.clone());

    // 3) 修改游戏显示多档记忆码率与清晰度后，重置游戏显示应恢复全部 13 项（含各档记忆码率）且不影响音频/桌面设置
    form.apply_streaming_immediate(|s| {
        s.desktop_sharpen_pct = 90;
        s.audio_output = AudioOutputMode::Hmd;
        s.set_game_resolution_and_clamp(VrResolutionPreset::Uhd);
        s.set_active_game_bitrate_mbps(300);
        s.set_game_codec_and_clamp(VrCodecPreference::Hevc);
        s.game_frame_buffer = false;
    })
    .unwrap();
    assert!(!form.is_game_display_default());
    assert!(!form.is_audio_default());

    let reset_game_cmd = form
        .reset_game_display_defaults()
        .unwrap()
        .expect("重置游戏显示应产出下发命令");
    assert!(matches!(
        reset_game_cmd,
        ControlCommand::UpdateStreamingSettings(_)
    ));
    assert!(form.is_game_display_default());
    assert_eq!(form.draft_streaming.game_resolution, VrResolutionPreset::Sd);
    assert_eq!(form.draft_streaming.game_codec, VrCodecPreference::Avc);
    assert!(form.draft_streaming.game_frame_buffer);
    assert_eq!(
        form.draft_streaming
            .game_bitrate
            .get(VrResolutionPreset::Uhd),
        150
    );
    // 重置游戏显示不影响桌面显示和音频设置
    assert_eq!(form.draft_streaming.desktop_sharpen_pct, 90);
    assert_eq!(form.draft_streaming.audio_output, AudioOutputMode::Hmd);
    assert!(!form.is_audio_default());

    // 4) 重置音频设置恢复全部音频项且不影响桌面显示
    let reset_audio_cmd = form
        .reset_audio_defaults()
        .unwrap()
        .expect("重置音频应产出下发命令");
    assert!(matches!(
        reset_audio_cmd,
        ControlCommand::UpdateStreamingSettings(ref s) if s.audio_output == AudioOutputMode::Both && s.audio_mic_enabled && s.audio_desktop_spatial_enabled
    ));
    assert!(form.is_audio_default());
    assert_eq!(form.draft_streaming.desktop_sharpen_pct, 90);

    // 5) 写入失败回滚到已提交基线
    form.finish_streaming_write_ok(form.draft_streaming.clone());
    form.apply_streaming_immediate(|s| s.game_asw = true)
        .unwrap();
    form.begin_write();
    form.finish_write_err("IPC 超时", true);
    assert!(!form.draft_streaming.game_asw);
    assert!(matches!(form.submit_feedback, Some(Err(_))));
}

// =============================================================================
// 4. 风险确认弹窗、3 秒倒计时门禁、色彩联动、VST 拾色器快照回滚与关闭策略测试
// =============================================================================

#[test]
fn risk_modals_3s_ultra_bitrate_gate_color_gamma_link_vst_picker_and_close_policy() {
    // 窗口默认与最小尺寸符合 990×600 原生基准
    assert_eq!(DEFAULT_WINDOW_WIDTH_PX, 990.0);
    assert_eq!(DEFAULT_WINDOW_HEIGHT_PX, 600.0);
    assert_eq!(MIN_WINDOW_WIDTH_PX, 990.0);
    assert_eq!(MIN_WINDOW_HEIGHT_PX, 600.0);

    // 1) 高画质 4 档（超高清 / 超高清+ / 传奇 / 传奇+）必须触发高画质风险确认拦截
    for preset in [
        VrResolutionPreset::Smooth,
        VrResolutionPreset::Sd,
        VrResolutionPreset::Hd,
        VrResolutionPreset::Uhd,
    ] {
        assert!(!preset.is_high_quality_risk());
    }
    for preset in [
        VrResolutionPreset::Ultra,
        VrResolutionPreset::UltraPlus,
        VrResolutionPreset::Legend,
        VrResolutionPreset::LegendPlus,
    ] {
        assert!(preset.is_high_quality_risk());
        let modal = UiModalState::HighQualityConfirm { target: preset };
        assert!(modal.is_open());
    }

    // 2) 高码率风险提示 (推荐码率, 600] 与超高码率 (>600) 3 秒强制倒计时门禁
    let mut form = SettingsFormState::default();
    form.apply_streaming_immediate(|s| {
        s.set_game_resolution_and_clamp(VrResolutionPreset::Hd);
    })
    .unwrap(); // 推荐 100 Mbps，AVC 允许上限 1000 Mbps
    form.set_active_game_bitrate_mbps(90);
    let s0 = form.schedule_bitrate_warning_check();
    assert_eq!(
        form.evaluate_bitrate_warning_if_latest(s0),
        BitrateWarningOutcome::None
    );

    // 首次超过推荐码率进入 (100, 600] -> 弹出 HighBitrate
    form.set_active_game_bitrate_mbps(260);
    let s1 = form.schedule_bitrate_warning_check();
    assert_eq!(
        form.evaluate_bitrate_warning_if_latest(s1),
        BitrateWarningOutcome::HighBitrate {
            bitrate_mbps: 260,
            recommended_mbps: 100,
        }
    );
    // 同一会话内再次处于高码率区不重复打扰
    form.set_active_game_bitrate_mbps(320);
    let s2 = form.schedule_bitrate_warning_check();
    assert_eq!(
        form.evaluate_bitrate_warning_if_latest(s2),
        BitrateWarningOutcome::None
    );

    // 首次突破 600 Mbps -> 弹出 UltraBitrate 并启动 3 秒强制倒计时门禁
    form.set_active_game_bitrate_mbps(780);
    let s3 = form.schedule_bitrate_warning_check();
    assert_eq!(
        form.evaluate_bitrate_warning_if_latest(s3),
        BitrateWarningOutcome::UltraBitrate { bitrate_mbps: 780 }
    );

    let mut ultra_modal = UiModalState::open_ultra_bitrate_warning(780);
    assert_eq!(
        ultra_modal,
        UiModalState::UltraBitrateWarning {
            bitrate_mbps: 780,
            countdown_remaining_secs: ULTRA_BITRATE_COUNTDOWN_SECS,
        }
    );
    assert!(!ultra_modal.can_confirm_ultra_bitrate());
    assert!(ultra_modal.tick_ultra_bitrate_countdown()); // 3 -> 2
    assert!(!ultra_modal.can_confirm_ultra_bitrate());
    assert!(ultra_modal.tick_ultra_bitrate_countdown()); // 2 -> 1
    assert!(!ultra_modal.can_confirm_ultra_bitrate());
    assert!(ultra_modal.tick_ultra_bitrate_countdown()); // 1 -> 0
    assert!(ultra_modal.can_confirm_ultra_bitrate());
    assert!(!ultra_modal.tick_ultra_bitrate_countdown()); // 保持 0 不下溢

    // 3) 色彩增强切至「关闭」联动伽马值设为 1.11
    form.draft_streaming.game_gamma_ui = 1.00;
    form.apply_streaming_immediate(|s| {
        s.game_color_mode = ColorMode::None;
        s.game_gamma_ui = COLOR_MODE_NONE_LINKED_UI_GAMMA;
    })
    .unwrap();
    assert_eq!(
        form.draft_streaming.game_gamma_ui,
        COLOR_MODE_NONE_LINKED_UI_GAMMA
    );
    assert!((form.draft_streaming.game_gamma_ui - 1.11).abs() < 1e-6);

    // 4) GPU 编码支持按 HostCapabilities 过滤置灰
    let gpu_caps = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    assert!(is_vr_codec_supported(&gpu_caps, VrCodecPreference::Avc));
    assert!(is_vr_codec_supported(&gpu_caps, VrCodecPreference::Hevc));
    assert!(!is_vr_codec_supported(
        &gpu_caps,
        VrCodecPreference::Hevc10Bit
    ));
    assert!(!is_vr_codec_supported(&gpu_caps, VrCodecPreference::Av1));

    // 5) VST 拾色器取消 100% 快照回滚 & 确认压入 history_colors 队首并映射容差/平滑
    let original_vst = VstChromaKey {
        enabled: true,
        key_color: [0.0, 1.0, 0.0],
        transparency: 0.9,
        similarity: 0.24,
        smoothness: 0.06,
        ..VstChromaKey::default()
    };
    let mut picker = VstColorPickerSession::open(Some(&original_vst));
    picker.set_rgb_u8(20, 140, 250);
    picker.set_transparency_pct(65.0);
    picker.set_tolerance_pct(50.0);
    picker.set_smooth_pct(100.0);
    assert!((picker.draft.similarity - 0.30).abs() < 1e-3);
    assert!((picker.draft.smoothness - 0.30).abs() < 1e-3);

    // 取消编辑必须完整还原打开前快照
    assert_eq!(picker.cancel_rollback(), Some(original_vst.clone()));

    // 确认提交必须将当前色压入队首并保证 validate 通过
    let committed = picker.confirm_commit().expect("合法拾色提交应通过校验");
    assert!(committed.enabled);
    assert!(!committed.history_colors.is_empty());
    assert_eq!(committed.history_colors[0].key_color, committed.key_color);
    assert_eq!(
        committed.history_colors[0].transparency,
        committed.transparency
    );

    // 6) 开发者模式开启确认弹窗与无损保留子项
    let dev_modal = UiModalState::DeveloperModeConfirm;
    assert!(dev_modal.is_open());
    form.apply_streaming_immediate(|s| {
        s.alpha_enabled = true;
        s.depth_enabled = true;
        s.developer_mode = false;
    })
    .unwrap();
    assert!(form.draft_streaming.alpha_enabled && form.draft_streaming.depth_enabled);
    form.apply_streaming_immediate(|s| s.developer_mode = true)
        .unwrap();
    assert!(form.draft_streaming.developer_mode);

    // 7) OpenXR 运行时切换失败回滚弹窗状态（单一状态源由 OpenXrRuntimeActivationView 承载）
    let oxr_default = OpenXrRuntimeActivationView::default();
    assert_eq!(oxr_default.preferred_runtime, None);
    let err_modal = UiModalState::OpenXrSwitchFailed {
        detail: "权限不足".to_owned(),
    };
    assert!(err_modal.is_open());

    // 8) 窗口关闭策略与 gui.json 隔离目录原子持久化
    let tmp = tempfile::tempdir().unwrap();
    let prefs_path = tmp.path().join("pico-rs").join("gui.json");
    let mut store = GuiPreferencesStore::load_or_default(Some(prefs_path.clone()));
    assert_eq!(store.prefs().close_to_tray, None);

    let idle_daemon = DaemonStateView::default();
    assert_eq!(
        decide_window_close_action(store.prefs().close_to_tray, true, &idle_daemon),
        CloseWindowDecision::AskTrayPreference
    );

    // 选择最小化到托盘 -> 写入 0o600 gui.json，再次加载恢复偏好并路由至 DetachToTray
    store.set_close_to_tray(true).unwrap();
    assert!(prefs_path.is_file());
    let mode = fs::metadata(&prefs_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let reloaded = GuiPreferencesStore::load_or_default(Some(prefs_path));
    assert_eq!(reloaded.prefs().close_to_tray, Some(true));
    assert_eq!(
        decide_window_close_action(reloaded.prefs().close_to_tray, true, &idle_daemon),
        CloseWindowDecision::DetachToTray
    );

    // 选择彻底退出：无活跃会话直接 ShutdownAgentAndQuit；离线直接 QuitImmediately；有活跃头显或活跃串流必须弹 ConfirmStreamingQuit
    store.set_close_to_tray(false).unwrap();
    assert_eq!(
        decide_window_close_action(Some(false), false, &idle_daemon),
        CloseWindowDecision::QuitImmediately
    );
    assert_eq!(
        decide_window_close_action(Some(false), true, &idle_daemon),
        CloseWindowDecision::ShutdownAgentAndQuit
    );

    let streaming_daemon = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO 4 Ultra".to_owned(),
            peer_ip: "192.168.51.20".to_owned(),
            hmd_battery_percent: Some(80),
            left_controller_battery_percent: Some(75),
            right_controller_battery_percent: Some(70),
            is_dp_vr: false,
        }),
        ..DaemonStateView::default()
    };
    assert!(matches!(
        decide_window_close_action(Some(false), true, &streaming_daemon),
        CloseWindowDecision::ConfirmStreamingQuit(_)
    ));

    let desktop_only_streaming = DaemonStateView {
        streaming_telemetry: StreamingTelemetryView {
            mode: ActiveStreamingMode::Desktop,
            ..StreamingTelemetryView::default()
        },
        ..DaemonStateView::default()
    };
    assert!(matches!(
        decide_window_close_action(Some(false), true, &desktop_only_streaming),
        CloseWindowDecision::ConfirmStreamingQuit(_)
    ));

    // 码率显示格式检查
    assert_eq!(format_bitrate_kbps(0), "0 Kbps");
    assert_eq!(format_bitrate_kbps(850), "850 Kbps");
    assert_eq!(format_bitrate_kbps(24_500), "24.5 Mbps");
}
