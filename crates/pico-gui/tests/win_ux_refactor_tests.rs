use std::fs;
use std::os::unix::fs::PermissionsExt;

use std::path::PathBuf;
use std::time::Duration;

use pico_gui::agent_launcher::AgentLaunchError;
use pico_gui::export::export_local_diagnostic_logs;
use pico_gui::i18n::{self, ALL_TEXT_KEYS, CapabilityMissingReason, VrCodecDisabledReason, tr};
use pico_gui::ipc_client::ControlClientError;
use pico_gui::lifecycle::{
    DEFAULT_WINDOW_HEIGHT_PX, DEFAULT_WINDOW_WIDTH_PX, MIN_WINDOW_HEIGHT_PX, MIN_WINDOW_WIDTH_PX,
};
use pico_gui::prefs::GuiPreferencesStore;
use pico_gui::state::{
    ActiveHeadsetRisk, AgentNoticeKind, BitrateWarningOutcome, CloseWindowDecision,
    LogSubscriptionController, LogViewerState, NavPage, PcNetworkKind, SettingsFormState,
    SettingsSubTab, StopAgentRiskInfo, SystemDiagSubTab, TOAST_DURATION_MS, ToastNotification,
    ULTRA_BITRATE_COUNTDOWN_SECS, UiModalState, VstColorPickerSession, decide_window_close_action,
    format_bitrate_kbps, is_vr_codec_supported, resolve_initial_route,
    should_clear_log_subscription_notice_on_reconnect, vr_codec_disabled_reason_for_locale,
    vr_codec_disabled_reason_kind,
};
use pico_ipc::control::{
    ActiveStreamingMode, AudioOutputMode, AuthorizedSessionView, COLOR_MODE_NONE_LINKED_UI_GAMMA,
    ColorMode, ConnectionStateView, ControlCommand, DaemonStateView, DiagnosticLogEntry,
    DiagnosticLogLevel, DiscoveredHeadsetView, FaceTrackingPreset, HostCapabilities,
    ManualPeerEndpointError, OpenXrRuntimeActivationView, OpenXrRuntimeChoice, StreamingSettings,
    StreamingTelemetryView, UiLanguagePreference, UiLocale, VideoAndMemoryCapabilities,
    VideoCodecCapability, VideoEncoderBackendKind, VrCodecPreference, VrResolutionPreset,
    VstChromaKey,
};
use pico_ipc::time::{MonotonicNs, WallUnixMs};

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

// =============================================================================
// 5. 方案 B「系统与诊断」3 子视图切换与零损耗日志订阅状态机全路径测试
// =============================================================================

#[test]
fn plan_b_system_diag_subtabs_and_zero_overhead_log_subscription_controller() {
    let mut ctrl = LogSubscriptionController::default();
    assert_eq!(ctrl.current_page(), NavPage::Device);
    assert_eq!(ctrl.diag_sub_tab(), SystemDiagSubTab::ServiceHardware);
    assert!(!ctrl.is_viewing_logs());
    assert_eq!(ctrl.active_subscription_level(), DiagnosticLogLevel::Warn);

    // 不在「系统与诊断 -> 诊断日志」时，即便尝试选择 Debug/Trace 也绝不提级后台订阅
    assert_eq!(ctrl.select_log_level(DiagnosticLogLevel::Trace), None);
    assert_eq!(ctrl.active_subscription_level(), DiagnosticLogLevel::Warn);

    // 切到「系统与诊断」默认子视图「服务与硬件」，依然不提级
    assert_eq!(ctrl.switch_page(NavPage::SystemDiag), None);
    assert!(!ctrl.is_viewing_logs());
    assert_eq!(ctrl.select_log_level(DiagnosticLogLevel::Debug), None);
    assert_eq!(ctrl.active_subscription_level(), DiagnosticLogLevel::Warn);

    // 切到「追踪与链路」子视图，依然不提级
    assert_eq!(
        ctrl.switch_diag_sub_tab(SystemDiagSubTab::TrackingLink),
        None
    );
    assert!(!ctrl.is_viewing_logs());
    assert_eq!(ctrl.select_log_level(DiagnosticLogLevel::Info), None);
    assert_eq!(ctrl.active_subscription_level(), DiagnosticLogLevel::Warn);

    // 切到「诊断日志」子视图后再手动选 Trace -> 立即提级到 Trace
    assert_eq!(
        ctrl.switch_diag_sub_tab(SystemDiagSubTab::DiagnosticLogs),
        None
    );
    assert!(ctrl.is_viewing_logs());
    assert_eq!(
        ctrl.select_log_level(DiagnosticLogLevel::Trace),
        Some(DiagnosticLogLevel::Trace)
    );
    assert_eq!(ctrl.active_subscription_level(), DiagnosticLogLevel::Trace);

    // 从「诊断日志」切回「服务与硬件」子视图 -> 自动降回 Warn
    assert_eq!(
        ctrl.switch_diag_sub_tab(SystemDiagSubTab::ServiceHardware),
        Some(DiagnosticLogLevel::Warn)
    );
    assert_eq!(ctrl.active_subscription_level(), DiagnosticLogLevel::Warn);

    // 再次进入「诊断日志」提级至 Debug，然后切到「追踪与链路」 -> 自动降回 Warn
    assert_eq!(
        ctrl.switch_diag_sub_tab(SystemDiagSubTab::DiagnosticLogs),
        None
    );
    assert_eq!(
        ctrl.select_log_level(DiagnosticLogLevel::Debug),
        Some(DiagnosticLogLevel::Debug)
    );
    assert_eq!(
        ctrl.switch_diag_sub_tab(SystemDiagSubTab::TrackingLink),
        Some(DiagnosticLogLevel::Warn)
    );
    assert_eq!(ctrl.active_subscription_level(), DiagnosticLogLevel::Warn);

    // 再次进入「诊断日志」提级至 Info，然后切往任意一级 Tab（设备/设置/帮助中心） -> 自动降回 Warn
    for target_page in [NavPage::Device, NavPage::Settings, NavPage::Support] {
        assert_eq!(ctrl.switch_page(NavPage::SystemDiag), None);
        assert_eq!(
            ctrl.switch_diag_sub_tab(SystemDiagSubTab::DiagnosticLogs),
            None
        );
        assert_eq!(
            ctrl.select_log_level(DiagnosticLogLevel::Info),
            Some(DiagnosticLogLevel::Info)
        );
        assert_eq!(
            ctrl.switch_page(target_page),
            Some(DiagnosticLogLevel::Warn),
            "从诊断日志切往 {target_page:?} 时必须自动降回 Warn"
        );
        assert_eq!(ctrl.active_subscription_level(), DiagnosticLogLevel::Warn);
    }

    // 环境变量路由映射校验
    assert_eq!(
        resolve_initial_route("system"),
        Some((NavPage::SystemDiag, Some(SystemDiagSubTab::ServiceHardware)))
    );
    assert_eq!(
        resolve_initial_route("tracking"),
        Some((NavPage::SystemDiag, Some(SystemDiagSubTab::TrackingLink)))
    );
    assert_eq!(
        resolve_initial_route("logs"),
        Some((NavPage::SystemDiag, Some(SystemDiagSubTab::DiagnosticLogs)))
    );
    assert_eq!(
        resolve_initial_route("support"),
        Some((NavPage::Support, None))
    );
}

// =============================================================================
// 6. tempdir 隔离下的本地完整诊断日志导出与 4 秒 Toast 生命周期测试
// =============================================================================

fn contains_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xF900..=0xFAFF
                | 0x3000..=0x303F
                | 0xFF00..=0xFFEF
        )
    })
}

#[test]
fn local_diagnostic_log_export_preserves_full_daemon_state_in_english_and_4s_toast_lifecycle() {
    let tmp = tempfile::tempdir().unwrap();
    let export_dir = tmp.path().join("isolated-exports");

    let daemon = DaemonStateView {
        revision: 42,
        host_gpu_name: Some("Vulkan Test Device".to_owned()),
        manual_detect_endpoint: Some("192.168.50.16:52766".to_owned()),
        discovered_headsets: vec![DiscoveredHeadsetView {
            service_id: "fixture-headset-01".to_owned(),
            display_name: Some("PICO 4 Ultra Fixture".to_owned()),
            peer_ip: "192.168.51.20".to_owned(),
            tcp_port: 29345,
            last_seen: WallUnixMs::from_raw_ms(1_700_000_000_000),
        }],
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO 4 Ultra".to_owned(),
            peer_ip: "192.168.51.20".to_owned(),
            hmd_battery_percent: Some(88),
            left_controller_battery_percent: Some(72),
            right_controller_battery_percent: None,
            is_dp_vr: false,
        }),
        streaming_settings: StreamingSettings::default(),
        ..DaemonStateView::default()
    };

    let mut logs = LogViewerState::with_capacity(64);
    logs.ingest_batch(
        3,
        vec![
            DiagnosticLogEntry {
                timestamp: WallUnixMs::from_raw_ms(1_700_000_000_123),
                level: DiagnosticLogLevel::Warn,
                target: "pico_agent::net".to_owned(),
                message: "wireless probe timed out, retrying".to_owned(),
            },
            DiagnosticLogEntry {
                timestamp: WallUnixMs::from_raw_ms(1_700_000_001_456),
                level: DiagnosticLogLevel::Error,
                target: "pico_agent::media".to_owned(),
                message: "video encoder forced keyframe refresh".to_owned(),
            },
        ],
    );
    logs.add_client_dropped(2);

    let exported_path = export_local_diagnostic_logs(&daemon, &logs, Some(&export_dir))
        .expect("tempdir 隔离导出本地日志必须成功");
    assert!(exported_path.is_file());
    assert!(exported_path.starts_with(&export_dir));
    let file_name = exported_path.file_name().unwrap().to_string_lossy();
    assert!(file_name.starts_with("pico-connect-logs-"));
    assert!(file_name.ends_with(".log"));

    let content = fs::read_to_string(&exported_path).unwrap();
    assert!(
        content.contains(
            "=== PICO Connect (pico-rs) Local Diagnostic Log & Daemon State Snapshot ==="
        )
    );
    assert!(content.contains("Log Summary: buffered=2 | server_dropped=3 | ui_dropped=2"));
    assert!(content.contains("Vulkan Test Device"));
    assert!(content.contains("PICO 4 Ultra"));
    assert!(content.contains("wireless probe timed out, retrying"));
    assert!(content.contains("video encoder forced keyframe refresh"));
    // 本地诊断导出不做脱敏、不做字段裁剪，完整保留 DaemonStateView 全部排障字段
    assert!(content.contains("\"peer_ip\": \"192.168.51.20\""));
    assert!(content.contains("\"manual_detect_endpoint\": \"192.168.50.16:52766\""));
    assert!(content.contains("\"service_id\": \"fixture-headset-01\""));
    assert!(content.contains("\"discovered_headsets\""));
    assert!(!content.to_ascii_lowercase().contains("sanitized"));
    assert!(!content.to_ascii_lowercase().contains("redacted"));
    assert!(
        !contains_cjk(&content),
        "local diagnostic log export must be pure English: {content}"
    );

    // 4 秒 Toast 生命周期验证
    let t0 = MonotonicNs::from_raw_ns(100_000_000_000);
    let ok_toast = ToastNotification::success("Logs exported", t0);
    assert!(!ok_toast.is_error);
    assert!(!ok_toast.is_expired(t0));
    assert!(
        !ok_toast.is_expired(t0.saturating_add_ns(((TOAST_DURATION_MS - 1) * 1_000_000) as i64))
    );
    assert!(ok_toast.is_expired(t0.saturating_add_ns((TOAST_DURATION_MS * 1_000_000) as i64)));

    let err_toast = ToastNotification::error("Permission denied", t0);
    assert!(err_toast.is_error);
    assert!(err_toast.is_expired(t0.saturating_add_ns((TOAST_DURATION_MS * 1_000_000) as i64)));
}

// =============================================================================
// 7. gui.json 语言偏好向后兼容持久化 + 全量 i18n 翻译表完整性与防漏翻测试
// =============================================================================

#[test]
fn gui_prefs_language_compat_and_full_i18n_translation_completeness_zero_cjk_in_en() {
    let tmp = tempfile::tempdir().unwrap();
    let prefs_path = tmp.path().join("gui.json");

    // 1) 旧版含 `"language"` 字段的 gui.json 必须无报错向后兼容加载，且保留 close_to_tray
    fs::write(&prefs_path, r#"{"close_to_tray": true, "language": "en"}"#).unwrap();
    let mut store = GuiPreferencesStore::load_or_default(Some(prefs_path.clone()));
    assert_eq!(store.close_to_tray(), Some(true));

    // 2) 重新原子保存（权限 0600）后，gui.json 严格只持久化 close_to_tray，不再双写 `"language"`
    store.set_close_to_tray(false).unwrap();
    let mode = fs::metadata(&prefs_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let saved_raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&prefs_path).unwrap()).unwrap();
    assert_eq!(saved_raw["close_to_tray"].as_bool(), Some(false));
    assert!(
        saved_raw.get("language").is_none(),
        "gui.json must only persist close_to_tray without language dual-write: {saved_raw}"
    );
    let reloaded = GuiPreferencesStore::load_or_default(Some(prefs_path));
    assert_eq!(reloaded.close_to_tray(), Some(false));

    // 语言偏好唯一通过 DaemonStateView.ui_language / ControlCommand::SetUiLanguage 驱动
    let mut daemon_state = DaemonStateView::default();
    assert_eq!(daemon_state.ui_language, UiLanguagePreference::Auto);
    for (pref, expected_locale) in [
        (UiLanguagePreference::En, UiLocale::En),
        (UiLanguagePreference::ZhCn, UiLocale::ZhCn),
    ] {
        let cmd = ControlCommand::SetUiLanguage(pref);
        assert_eq!(cmd, ControlCommand::SetUiLanguage(pref));
        daemon_state.ui_language = pref;
        assert_eq!(daemon_state.ui_language.resolve_system(), expected_locale);
    }

    // 3) 全量 TextKey 完备性断言：ZhCn 非空、En 非空且零 CJK 字符，且不再残留“脱敏/sanitized/redacted”
    for &key in ALL_TEXT_KEYS {
        let zh = tr(UiLocale::ZhCn, key);
        let en = tr(UiLocale::En, key);
        assert!(!zh.trim().is_empty(), "ZhCn translation empty for {key:?}");
        assert!(!en.trim().is_empty(), "En translation empty for {key:?}");
        assert!(
            !contains_cjk(en),
            "En translation for {key:?} contains CJK characters: {en}"
        );
        assert!(
            !zh.contains("脱敏"),
            "ZhCn translation for {key:?} still mentions 脱敏: {zh}"
        );
        assert!(
            !en.to_ascii_lowercase().contains("sanitized")
                && !en.to_ascii_lowercase().contains("redacted"),
            "En translation for {key:?} still mentions sanitized/redacted: {en}"
        );
    }

    // 4) 全量枚举与领域翻译器校验
    let assert_bilingual = |ctx: &str, zh: &str, en: &str| {
        assert!(!zh.trim().is_empty(), "ZhCn empty for {ctx}");
        assert!(!en.trim().is_empty(), "En empty for {ctx}");
        assert!(!contains_cjk(en), "En contains CJK for {ctx}: {en}");
    };

    for page in [
        NavPage::Device,
        NavPage::Settings,
        NavPage::Support,
        NavPage::SystemDiag,
    ] {
        assert_bilingual(
            "nav_page_title",
            i18n::nav_page_title(UiLocale::ZhCn, page),
            i18n::nav_page_title(UiLocale::En, page),
        );
    }
    for tab in SettingsSubTab::ALL {
        assert_bilingual(
            "settings_sub_tab_title",
            i18n::settings_sub_tab_title(UiLocale::ZhCn, tab),
            i18n::settings_sub_tab_title(UiLocale::En, tab),
        );
    }
    for sub in SystemDiagSubTab::ALL {
        assert_bilingual(
            "system_diag_sub_tab_title",
            i18n::system_diag_sub_tab_title(UiLocale::ZhCn, sub),
            i18n::system_diag_sub_tab_title(UiLocale::En, sub),
        );
    }
    for level in [
        DiagnosticLogLevel::Error,
        DiagnosticLogLevel::Warn,
        DiagnosticLogLevel::Info,
        DiagnosticLogLevel::Debug,
        DiagnosticLogLevel::Trace,
    ] {
        assert_bilingual(
            "log_level_label",
            i18n::log_level_label(UiLocale::ZhCn, level),
            i18n::log_level_label(UiLocale::En, level),
        );
    }
    for preset in VrResolutionPreset::ALL {
        assert_bilingual(
            "vr_resolution_label",
            i18n::vr_resolution_label(UiLocale::ZhCn, preset),
            i18n::vr_resolution_label(UiLocale::En, preset),
        );
        assert_bilingual(
            "vr_resolution_gpu_subtitle",
            &i18n::vr_resolution_gpu_subtitle(UiLocale::ZhCn, preset),
            &i18n::vr_resolution_gpu_subtitle(UiLocale::En, preset),
        );
    }
    for mode in [
        ColorMode::None,
        ColorMode::Default,
        ColorMode::Rec2020,
        ColorMode::Hsv14,
    ] {
        assert_bilingual(
            "color_mode_label",
            i18n::color_mode_label(UiLocale::ZhCn, mode),
            i18n::color_mode_label(UiLocale::En, mode),
        );
    }
    for ft in [
        FaceTrackingPreset::Off,
        FaceTrackingPreset::FaceOnly,
        FaceTrackingPreset::HybridFtLipsync,
        FaceTrackingPreset::VrcftCompat,
    ] {
        assert_bilingual(
            "face_tracking_label",
            i18n::face_tracking_label(UiLocale::ZhCn, ft),
            i18n::face_tracking_label(UiLocale::En, ft),
        );
        if let (Some(zh), Some(en)) = (
            i18n::face_tracking_subtitle(UiLocale::ZhCn, ft),
            i18n::face_tracking_subtitle(UiLocale::En, ft),
        ) {
            assert_bilingual("face_tracking_subtitle", zh, en);
        }
    }
    for out in [
        AudioOutputMode::Hmd,
        AudioOutputMode::Pc,
        AudioOutputMode::Both,
    ] {
        assert_bilingual(
            "audio_output_label",
            i18n::audio_output_label(UiLocale::ZhCn, out),
            i18n::audio_output_label(UiLocale::En, out),
        );
    }
    for mode in [
        ActiveStreamingMode::Idle,
        ActiveStreamingMode::Desktop,
        ActiveStreamingMode::VrStereo,
    ] {
        assert_bilingual(
            "active_streaming_mode_label",
            i18n::active_streaming_mode_label(UiLocale::ZhCn, mode),
            i18n::active_streaming_mode_label(UiLocale::En, mode),
        );
    }
    // 语言选项：仅 ZhCn 自身标签在英文模式下特意保持 `"简体中文"`
    assert_eq!(
        i18n::language_pref_label(UiLocale::En, UiLanguagePreference::Auto),
        "Follow System"
    );
    assert_eq!(
        i18n::language_pref_label(UiLocale::ZhCn, UiLanguagePreference::Auto),
        "跟随系统"
    );
    assert_eq!(
        i18n::language_pref_label(UiLocale::En, UiLanguagePreference::ZhCn),
        "简体中文"
    );
    assert_eq!(
        i18n::language_pref_label(UiLocale::En, UiLanguagePreference::En),
        "English"
    );
    for net in [
        PcNetworkKind::Wired,
        PcNetworkKind::Wireless,
        PcNetworkKind::Unknown,
    ] {
        assert_bilingual(
            "pc_network_mode_label",
            i18n::pc_network_mode_label(UiLocale::ZhCn, net),
            i18n::pc_network_mode_label(UiLocale::En, net),
        );
    }
    for cap in [
        CapabilityMissingReason::ClipboardSync,
        CapabilityMissingReason::AudioPipeline,
        CapabilityMissingReason::HostInputCapture,
    ] {
        assert_bilingual(
            "capability_disabled_reason",
            i18n::capability_disabled_reason(UiLocale::ZhCn, cap),
            i18n::capability_disabled_reason(UiLocale::En, cap),
        );
    }
    assert_bilingual(
        "agent_notice_message",
        i18n::agent_notice_message(UiLocale::ZhCn, AgentNoticeKind::StoppedGracefully),
        i18n::agent_notice_message(UiLocale::En, AgentNoticeKind::StoppedGracefully),
    );
    for err in [
        AgentLaunchError::OverrideNotFound {
            path: PathBuf::from("/tmp/missing"),
        },
        AgentLaunchError::NotRegularFile {
            path: PathBuf::from("/tmp/dir"),
        },
        AgentLaunchError::PermissionDenied {
            path: PathBuf::from("/tmp/noexec"),
        },
        AgentLaunchError::BinaryNotFound,
        AgentLaunchError::SpawnFailed {
            path: PathBuf::from("/tmp/bin"),
            kind: std::io::ErrorKind::NotFound,
            os_code: Some(libc::ENOENT),
        },
        AgentLaunchError::ExitedEarly {
            code: Some(1),
            signal: None,
        },
        AgentLaunchError::StartupTimeout {
            timeout: Duration::from_secs(5),
        },
    ] {
        assert_bilingual(
            "agent_launch_error_message",
            &i18n::agent_launch_error_message(UiLocale::ZhCn, &err),
            &i18n::agent_launch_error_message(UiLocale::En, &err),
        );
    }
    for err in [
        ControlClientError::Offline,
        ControlClientError::Disconnected,
        ControlClientError::Detached,
        ControlClientError::ServerRejected("invalid state".to_owned()),
        ControlClientError::Transport("broken pipe".to_owned()),
    ] {
        assert_bilingual(
            "control_client_error_message",
            &i18n::control_client_error_message(UiLocale::ZhCn, &err),
            &i18n::control_client_error_message(UiLocale::En, &err),
        );
    }
    for err in [
        ManualPeerEndpointError::Empty,
        ManualPeerEndpointError::Ipv6OrExtraColon,
        ManualPeerEndpointError::InvalidIpv4("999.0.0.1".to_owned()),
        ManualPeerEndpointError::EmptyPort,
        ManualPeerEndpointError::InvalidPortFormat("abc".to_owned()),
        ManualPeerEndpointError::PortOutOfRange("70000".to_owned()),
        ManualPeerEndpointError::ZeroPort,
    ] {
        assert_bilingual(
            "manual_peer_error_message",
            &i18n::manual_peer_error_message(UiLocale::ZhCn, &err),
            &i18n::manual_peer_error_message(UiLocale::En, &err),
        );
    }
    let risk = StopAgentRiskInfo {
        active_headset: Some(ActiveHeadsetRisk::Authorized {
            hmd_name: "PICO 4 Ultra".to_owned(),
            peer_ip: "192.168.1.50".to_owned(),
        }),
        active_headset_label: None,
        active_openxr_sessions: 2,
    };
    let zh_risk = i18n::stop_agent_risk_lines(UiLocale::ZhCn, &risk);
    let en_risk = i18n::stop_agent_risk_lines(UiLocale::En, &risk);
    assert_eq!(zh_risk.len(), 2);
    assert_eq!(en_risk.len(), 2);
    for (z, e) in zh_risk.iter().zip(en_risk.iter()) {
        assert_bilingual("stop_agent_risk_lines", z, e);
    }
    // 核对参数化导出文案不含“脱敏/sanitized/redacted”
    let desc_zh = i18n::format_log_export_desc(UiLocale::ZhCn, 12);
    let desc_en = i18n::format_log_export_desc(UiLocale::En, 12);
    assert_bilingual("format_log_export_desc", &desc_zh, &desc_en);
    assert!(!desc_zh.contains("脱敏"));
    assert!(!desc_en.to_ascii_lowercase().contains("sanitized"));
    assert!(!desc_en.to_ascii_lowercase().contains("redacted"));

    // 核对所有 VrCodecDisabledReason 变体中英文非空且英文零 CJK
    for reason in [
        VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Avc),
        VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Hevc),
        VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Hevc10Bit),
        VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Av1),
        VrCodecDisabledReason::Av1PipelineNotIntegrated,
        VrCodecDisabledReason::VulkanVideoBackendUnavailable,
        VrCodecDisabledReason::CapabilitiesPendingOrUnavailable,
    ] {
        assert_bilingual(
            "vr_codec_disabled_reason_detail",
            i18n::vr_codec_disabled_reason_detail(UiLocale::ZhCn, reason),
            i18n::vr_codec_disabled_reason_detail(UiLocale::En, reason),
        );
    }
}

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
    let state_src = fs::read_to_string(manifest_dir.join("src/state.rs")).unwrap();
    let ui_mod_src = fs::read_to_string(manifest_dir.join("src/ui/mod.rs")).unwrap();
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

    let mod_src = fs::read_to_string(manifest_dir.join("src/ui/mod.rs")).unwrap();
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

    let modal_src = fs::read_to_string(manifest_dir.join("src/ui/confirm_modal.rs")).unwrap();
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
    let settings_src = fs::read_to_string(manifest_dir.join("src/ui/settings_view.rs")).unwrap();
    assert!(
        settings_src.contains("let mic_vol_disabled = audio_disabled || !s.audio_mic_enabled;")
    );
    assert!(settings_src.contains(".disabled(mic_vol_disabled)"));
    assert!(settings_src.contains("AudioMicDenoiseDisabledSub"));
    assert!(settings_src.contains("AudioAutoSwitchMicDisabledSub"));
    assert!(settings_src.contains("sw-audio-mic-denoise"));
    assert!(settings_src.contains("sw-audio-auto-mic"));

    let mod_src = fs::read_to_string(manifest_dir.join("src/ui/mod.rs")).unwrap();
    assert!(mod_src.contains("&audio_mic_vol_slider,"));
    assert!(mod_src.contains("set_audio_mic_volume_pct(pct)"));

    let tracking_src = fs::read_to_string(manifest_dir.join("src/ui/tracking_view.rs")).unwrap();
    assert!(tracking_src.contains("MetricTargetBitrate"));
    assert!(tracking_src.contains("MetricAutoBitrateStatus"));
    assert!(tracking_src.contains("AbrBadgeActive"));
}

#[test]
fn stage_b_host_input_capture_native_auto_km_gating_and_no_custom_diag_controls() {
    use std::path::Path;

    use pico_gui::i18n::TextKey;
    use pico_gui::state::HostCapabilityGates;
    use pico_ipc::control::DesktopPortalCapabilities;

    // 1) Native Windows "Settings -> General -> Auto KM Reverse Control" (auto_km_reverse_control)
    let mut form = SettingsFormState::from_daemon_state(&DaemonStateView::default());
    assert!(!form.draft_policy.auto_km_reverse_control);

    let cmd_on = form
        .apply_policy_immediate(|p| p.auto_km_reverse_control = true)
        .expect("enabling auto_km_reverse_control must emit UpdateConnectPolicy");
    assert!(matches!(
        cmd_on,
        ControlCommand::UpdateConnectPolicy {
            auto_km_reverse_control: true,
            ..
        }
    ));
    form.begin_write();
    form.finish_policy_write_ok(form.draft_policy.clone());

    let cmd_off = form
        .apply_policy_immediate(|p| p.auto_km_reverse_control = false)
        .expect("disabling auto_km_reverse_control must emit UpdateConnectPolicy");
    assert!(matches!(
        cmd_off,
        ControlCommand::UpdateConnectPolicy {
            auto_km_reverse_control: false,
            ..
        }
    ));

    // 2) Capability gating: disabled when /dev/input/event* evdev read permission is missing;
    //    disabled reason must explain bilingual input-group grant (`sudo usermod -aG input $USER`).
    let caps_none = HostCapabilities::default();
    for locale in [UiLocale::ZhCn, UiLocale::En] {
        let gates = HostCapabilityGates::from_capabilities_for_locale(&caps_none, locale);
        assert!(!gates.host_input_capture.available);
        let reason = gates
            .host_input_capture
            .disabled_reason
            .expect("unavailable host_input_capture must explain why");
        assert!(!reason.trim().is_empty());
        assert!(
            reason.contains("/dev/input/event*"),
            "disabled reason must mention /dev/input/event*: {reason}"
        );
        assert!(
            reason.contains("sudo usermod -aG input $USER"),
            "disabled reason must include input group grant command: {reason}"
        );
        if locale == UiLocale::En {
            assert!(
                !contains_cjk(reason),
                "En disabled reason contains CJK: {reason}"
            );
        }
    }

    let caps_evdev = HostCapabilities {
        desktop_portal: DesktopPortalCapabilities {
            evdev_input_capture: true,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    assert!(
        HostCapabilityGates::from_capabilities_for_locale(&caps_evdev, UiLocale::ZhCn)
            .host_input_capture
            .available
    );
    assert!(
        HostCapabilityGates::from_capabilities_for_locale(&caps_evdev, UiLocale::En)
            .host_input_capture
            .available
    );

    // 3) Native General -> Auto KM Reverse Control bilingual copy matches Windows PICO Connect
    let zh_title = tr(UiLocale::ZhCn, TextKey::GeneralAutoKmTitle);
    let zh_sub = tr(UiLocale::ZhCn, TextKey::GeneralAutoKmSub);
    let en_title = tr(UiLocale::En, TextKey::GeneralAutoKmTitle);
    let en_sub = tr(UiLocale::En, TextKey::GeneralAutoKmSub);
    assert_eq!(zh_title, "自动接入键鼠反控");
    assert!(zh_sub.contains("Ctrl + Alt + K"));
    assert!(!en_title.trim().is_empty() && !contains_cjk(en_title));
    assert!(en_sub.contains("Ctrl + Alt + K") && !contains_cjk(en_sub));

    // 4) UI source guardrails: ZERO custom desktop-input/PCH/virtual-display controls anywhere in
    //    Settings, Device, or System & Diagnostics; only native sw-general-auto-km + read-only capabilities matrix remain.
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let settings_src = fs::read_to_string(manifest_dir.join("src/ui/settings_view.rs")).unwrap();
    assert!(settings_src.contains("sw-general-auto-km"));
    assert!(settings_src.contains("gates.host_input_capture.available"));
    assert!(!settings_src.contains("sw-desktop-host-input-capture"));
    assert!(!settings_src.contains("sw-desktop-remote-input"));
    assert!(!settings_src.contains("popover-host-capture-edge"));
    assert!(!settings_src.contains("ButtonCustomVariant"));

    let conn_src = fs::read_to_string(manifest_dir.join("src/ui/connection_view.rs")).unwrap();
    assert!(!conn_src.contains("btn-device-pch-toggle"));
    assert!(!conn_src.contains("HostInputControlRowTitle"));
    assert!(!conn_src.contains("set_host_input_capture_active"));
    assert!(!conn_src.contains("ButtonCustomVariant"));

    let diag_src = fs::read_to_string(manifest_dir.join("src/ui/system_diag_view.rs")).unwrap();
    for forbidden in [
        "SysDesktopInputCard",
        "sw-desktop-remote-input",
        "sw-desktop-host-input-capture",
        "popover-host-capture-edge",
        "btn-sys-pch-toggle",
        "set_host_input_capture_active",
        "Switch::new",
        "Popover::new",
        "ButtonCustomVariant",
    ] {
        assert!(
            !diag_src.contains(forbidden),
            "system_diag_view.rs must not contain custom control {forbidden}"
        );
    }
    assert!(diag_src.contains("CapHostInputCaptureBackend"));
    assert!(diag_src.contains("CapEvdevInputCapture"));
    assert!(diag_src.contains("CapEvdevPermissionHint"));
    assert!(diag_src.contains("CapDesktopInputInjection"));
    assert!(diag_src.contains("CapVirtualDisplayBackend"));
    // Legacy Wayland overlay / pointer-constraints / Portal InputCapture copy must be completely gone.
    let i18n_src = fs::read_to_string(manifest_dir.join("src/i18n.rs")).unwrap();
    for legacy in [
        "InputCapture Portal",
        "InputCapture EIS",
        "input_capture_eis",
        "Layer Shell",
        "pointer-constraints",
        "pointer_constraints",
        "CapWaylandPointerCapture",
        "HostInputBackendWayland",
        "HostInputBackendPortalEis",
    ] {
        assert!(
            !i18n_src.contains(legacy),
            "i18n.rs must not contain removed legacy copy {legacy:?}"
        );
        assert!(
            !diag_src.contains(legacy),
            "system_diag_view.rs must not contain removed legacy symbol {legacy:?}"
        );
    }
}

#[test]
fn stage_c_virtual_display_gating_bilingual_i18n_and_ui_guardrails() {
    use pico_ipc::control::DesktopPortalCapabilities;
    use std::path::Path;

    // 1) Unsupported environment (niri 26.04 profile): virtual display capability is honestly false
    let niri_caps = HostCapabilities {
        desktop_portal: DesktopPortalCapabilities {
            wayland_image_copy_capture: true,
            wayland_virtual_pointer: true,
            wayland_virtual_keyboard: true,
            evdev_input_capture: true,
            screencast_virtual_source: false,
            compositor_virtual_output_ipc: false,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    assert!(!niri_caps.desktop_portal.supports_virtual_display());
    assert!(!DaemonStateView::default().virtual_display.available);

    // 2) Supported environments unlock supports_virtual_display()
    for caps in [
        HostCapabilities {
            desktop_portal: DesktopPortalCapabilities {
                screencast_virtual_source: true,
                ..DesktopPortalCapabilities::default()
            },
            ..HostCapabilities::default()
        },
        HostCapabilities {
            desktop_portal: DesktopPortalCapabilities {
                compositor_virtual_output_ipc: true,
                ..DesktopPortalCapabilities::default()
            },
            ..HostCapabilities::default()
        },
    ] {
        assert!(caps.desktop_portal.supports_virtual_display());
    }

    // 3) Full bilingual coverage for virtual display backend diagnostic formatter
    for (backend_name, sc_v, comp_ipc) in [
        (None, false, false),
        (Some("XDG ScreenCast Portal (Virtual)"), true, false),
        (Some("Wayland Headless Output IPC (Hyprland)"), false, true),
        (Some("Wayland Headless Output IPC (Sway)"), false, true),
        (None, true, false),
        (None, false, true),
    ] {
        let zh = i18n::format_virtual_display_backend_value(
            UiLocale::ZhCn,
            backend_name,
            sc_v,
            comp_ipc,
        );
        let en =
            i18n::format_virtual_display_backend_value(UiLocale::En, backend_name, sc_v, comp_ipc);
        assert!(!zh.trim().is_empty());
        assert!(!en.trim().is_empty());
        assert!(!contains_cjk(&en), "En backend label contains CJK: {en}");
        // User-facing labels must not hardcode compositor brand names or internal struct names
        for label in [&zh, &en] {
            assert!(!label.contains("Hyprland"));
            assert!(!label.contains("Sway"));
            assert!(!label.contains("VirtualOutputProvider"));
        }
    }

    // 4) UI source guardrails: virtual display status lives strictly inside read-only capability matrix
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let settings_src = fs::read_to_string(manifest_dir.join("src/ui/settings_view.rs")).unwrap();
    assert!(!settings_src.contains("DesktopVirtualDisplayTitle"));
    assert!(!settings_src.contains("ButtonCustomVariant"));

    let diag_src = fs::read_to_string(manifest_dir.join("src/ui/system_diag_view.rs")).unwrap();
    assert!(!diag_src.contains("DesktopVirtualDisplayTitle"));
    assert!(diag_src.contains("CapVirtualDisplay"));
    assert!(diag_src.contains("CapVirtualDisplayBackend"));
    assert!(diag_src.contains("format_virtual_display_backend_value"));
    assert!(!diag_src.contains("ButtonCustomVariant"));
}

// =============================================================================
// 9. 第 1 轮代码审查 + QA 专项回归测试（后端本地化与 system_caps 路由）
// =============================================================================

#[test]
fn review_r1_and_qa_r1_pch_backend_localization_and_system_caps_route() {
    use pico_gui::lifecycle::resolve_initial_route_with_caps_env;
    use pico_gui::state::{
        resolve_initial_route_with_caps, should_expand_caps_matrix_for_initial_route,
    };
    use std::path::Path;

    // 1) 主机键鼠捕获后端名在 zh-CN / en-US 下统一本地化（诊断矩阵，纯 Linux evdev 路线）
    let all_raw_backends = ["Linux evdev (/dev/input)", "Custom Host Input Capture"];
    let forbidden_zh_english_phrases = ["Custom Host Input Capture"];

    for raw in all_raw_backends {
        let zh_name = i18n::format_host_input_backend_name(UiLocale::ZhCn, raw);
        let en_name = i18n::format_host_input_backend_name(UiLocale::En, raw);
        assert!(!zh_name.trim().is_empty());
        assert!(!en_name.trim().is_empty());
        assert!(
            !contains_cjk(&en_name),
            "En backend label for {raw} contains CJK: {en_name}"
        );
        for phrase in forbidden_zh_english_phrases {
            assert!(
                !zh_name.contains(phrase),
                "ZhCn backend label for {raw} must not leak raw English phrase {phrase:?}: {zh_name}"
            );
        }

        // 诊断矩阵 CapHostInputCaptureBackend 行复用同一本地化映射
        assert_eq!(
            i18n::format_host_input_backend_value(UiLocale::ZhCn, Some(raw), true),
            zh_name
        );
        assert_eq!(
            i18n::format_host_input_backend_value(UiLocale::En, Some(raw), true),
            en_name
        );
    }

    // 空串 / None 场景下诊断矩阵值按 evdev 权限支持状态输出对应中英文，无权限时给出清晰提示
    for empty in [None, Some(""), Some("   ")] {
        let zh_ready = i18n::format_host_input_backend_value(UiLocale::ZhCn, empty, true);
        let en_ready = i18n::format_host_input_backend_value(UiLocale::En, empty, true);
        let zh_unavail = i18n::format_host_input_backend_value(UiLocale::ZhCn, empty, false);
        let en_unavail = i18n::format_host_input_backend_value(UiLocale::En, empty, false);
        assert!(!zh_ready.trim().is_empty());
        assert!(!en_ready.trim().is_empty() && !contains_cjk(&en_ready));
        assert!(!zh_unavail.trim().is_empty());
        assert!(!en_unavail.trim().is_empty() && !contains_cjk(&en_unavail));
        assert_ne!(zh_ready, zh_unavail);
        assert_ne!(en_ready, en_unavail);
    }
    let zh_hint = tr(UiLocale::ZhCn, i18n::TextKey::CapEvdevPermissionHint);
    let en_hint = tr(UiLocale::En, i18n::TextKey::CapEvdevPermissionHint);
    assert!(zh_hint.contains("sudo usermod -aG input $USER"));
    assert!(en_hint.contains("sudo usermod -aG input $USER") && !contains_cjk(en_hint));

    // 2) system_diag_view.rs 仅包含 3 张原生 Linux 系统/硬件卡片且使用统一本地化函数
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let diag_src = fs::read_to_string(manifest_dir.join("src/ui/system_diag_view.rs")).unwrap();
    assert!(diag_src.contains("i18n::format_host_input_backend_value("));
    assert!(diag_src.contains("daemon.virtual_display.available"));
    assert_eq!(
        diag_src.matches("section_card(cx)").count(),
        3,
        "System & Diagnostics -> Service & Hardware must have strictly 3 cards (service, OpenXR, read-only capabilities)"
    );

    // 3) PICO_GUI_INITIAL_PAGE=system_caps / diag_caps 初始路由定位到「系统与诊断 -> 服务与硬件」并自动展开能力探测矩阵
    for caps_alias in ["system_caps", "diag_caps", "SYSTEM_CAPS", "  diag_caps  "] {
        assert_eq!(
            resolve_initial_route(caps_alias),
            Some((NavPage::SystemDiag, Some(SystemDiagSubTab::ServiceHardware)))
        );
        assert!(should_expand_caps_matrix_for_initial_route(caps_alias));
        assert_eq!(
            resolve_initial_route_with_caps(caps_alias),
            Some((
                NavPage::SystemDiag,
                Some(SystemDiagSubTab::ServiceHardware),
                true
            ))
        );
        assert_eq!(
            resolve_initial_route_with_caps_env(Some(caps_alias)),
            Some((
                NavPage::SystemDiag,
                Some(SystemDiagSubTab::ServiceHardware),
                true
            ))
        );
    }
    // 常规页面路由默认仍保持能力探测矩阵折叠（false）
    for normal_route in [
        "system", "device", "settings", "tracking", "logs", "support",
    ] {
        assert!(!should_expand_caps_matrix_for_initial_route(normal_route));
        let (_, _, expand) =
            resolve_initial_route_with_caps(normal_route).expect("valid route must resolve");
        assert!(
            !expand,
            "normal route {normal_route:?} must keep capabilities_matrix_expanded = false"
        );
    }
    assert_eq!(resolve_initial_route_with_caps_env(None), None);
    assert_eq!(
        resolve_initial_route_with_caps_env(Some("unknown_page")),
        None
    );
}

// =============================================================================
// 10. 原生 Windows PICO Connect v20.6.7.8 逐页对齐与设置子 Tab 路由专项护栏测试
// =============================================================================

#[test]
fn windows_native_pages_strict_alignment_guardrails_and_settings_subtab_routes() {
    use pico_gui::lifecycle::resolve_initial_route_full_env;
    use pico_gui::state::{InitialGuiRoute, resolve_initial_route_full};
    use std::path::Path;

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let settings_src = fs::read_to_string(manifest_dir.join("src/ui/settings_view.rs")).unwrap();
    let conn_src = fs::read_to_string(manifest_dir.join("src/ui/connection_view.rs")).unwrap();

    // 1) 「设置 -> 桌面显示」严格仅包含原生 Windows 的 3 张卡片（文字锐化 / 抗闪烁强度 / 跨端剪贴板）
    let desktop_fn = settings_src
        .split("fn render_desktop_display_tab(")
        .nth(1)
        .and_then(|s| s.split("fn render_game_display_tab(").next())
        .expect("render_desktop_display_tab must exist");
    assert_eq!(
        desktop_fn.matches("grouped_card_row(").count(),
        3,
        "Desktop Display tab must contain strictly 3 native Windows cards"
    );
    assert!(desktop_fn.contains("TextKey::DesktopTextSharpenTitle"));
    assert!(desktop_fn.contains("TextKey::DesktopAntiFlickerTitle"));
    assert!(desktop_fn.contains("TextKey::DesktopClipboardTitle"));
    for forbidden in [
        "DesktopRemoteInputTitle",
        "HostInputCaptureTitle",
        "HostInputTriggerEdgeTitle",
        "DesktopVirtualDisplayTitle",
    ] {
        assert!(
            !desktop_fn.contains(forbidden),
            "Desktop Display tab must not contain non-Windows item {forbidden}"
        );
    }

    // 2) 「设置 -> 通用」严格保留原生 7 项与原生顺序
    let general_fn = settings_src
        .split("fn render_general_tab(")
        .nth(1)
        .and_then(|s| s.split("fn render_lab_tab(").next())
        .expect("render_general_tab must exist");
    assert_eq!(
        general_fn.matches("grouped_card_row(").count(),
        7,
        "General tab must preserve all 7 native Windows rows"
    );
    let expected_general_order = [
        "TextKey::GeneralAutoBitrateTitle",
        "TextKey::GeneralConfirmWirelessTitle",
        "TextKey::GeneralAutoKmTitle",
        "TextKey::GeneralAutostartTitle",
        "TextKey::GeneralCloseToTrayTitle",
        "TextKey::GeneralLanguageTitle",
        "TextKey::GeneralSoftwareVersionTitle",
    ];
    let mut last_pos = 0usize;
    for key in expected_general_order {
        let pos = general_fn
            .find(key)
            .unwrap_or_else(|| panic!("General tab missing {key}"));
        assert!(
            pos >= last_pos,
            "General tab item {key} is out of native Windows order"
        );
        last_pos = pos;
    }

    // 3) 「设备」已连接页底部面板严格仅保留游戏串流性能面板开关与桌面双三列参数，不含非 Windows PCH 控制行
    let connected_fn = conn_src
        .split("fn render_connected_device_state(")
        .nth(1)
        .and_then(|s| s.split("fn render_device_battery_slot(").next())
        .expect("render_connected_device_state must exist");
    assert!(connected_fn.contains("TextKey::GamePerfPanelToggle"));
    assert!(connected_fn.contains("TextKey::DesktopPerfPanelTitle"));
    assert!(connected_fn.contains("TextKey::DesktopScreenParamsTitle"));
    for forbidden in [
        "HostInputControlRowTitle",
        "btn-device-pch-toggle",
        "set_host_input_capture_active",
        "HostInputStatusActive",
    ] {
        assert!(
            !connected_fn.contains(forbidden),
            "Connected Device page must not contain non-Windows control {forbidden}"
        );
    }

    // 4) 完整初始路由支持全部 5 个「设置」子 Tab（兼容既有所有别名）
    for (raw, expected_sub) in [
        ("settings", SettingsSubTab::DesktopDisplay),
        ("settings_desktop", SettingsSubTab::DesktopDisplay),
        ("settings_game", SettingsSubTab::GameDisplay),
        ("settings_audio", SettingsSubTab::Audio),
        ("settings_general", SettingsSubTab::General),
        ("settings_lab", SettingsSubTab::Lab),
    ] {
        let route = resolve_initial_route_full(raw).expect("settings route must resolve");
        assert_eq!(
            route,
            InitialGuiRoute {
                page: NavPage::Settings,
                settings_sub_tab: Some(expected_sub),
                diag_sub_tab: None,
                expand_caps_matrix: false,
            }
        );
        assert_eq!(resolve_initial_route_full_env(Some(raw)), Some(route));
    }
}

#[test]
fn clock_offset_residual_and_monotonic_baseline_formatting_no_truncation() {
    use pico_gui::state::{
        format_clock_drift_ms, format_clock_residual_offset_ns, format_monotonic_baseline_delta_ns,
    };

    // 1) Aligned residual clock offset: compact sub-ms values + adaptive units for extreme outliers
    assert_eq!(format_clock_residual_offset_ns(0), "0.00 ms");
    assert_eq!(format_clock_residual_offset_ns(-4_000), "0.00 ms");
    assert_eq!(format_clock_residual_offset_ns(80_000), "+0.08 ms");
    assert_eq!(format_clock_residual_offset_ns(-20_000), "-0.02 ms");
    assert_eq!(format_clock_residual_offset_ns(12_340_000), "+12.34 ms");
    assert_eq!(format_clock_residual_offset_ns(2_500_000_000), "+2.50 s");
    assert_eq!(
        format_clock_residual_offset_ns(142_962_580_948_500),
        "+39.7 h"
    );
    for sample in [
        0i64,
        80_000,
        -20_000,
        -12_340_000,
        2_500_000_000,
        142_962_580_948_500,
        -400_000_000_000_000,
    ] {
        let formatted = format_clock_residual_offset_ns(sample);
        assert!(
            formatted.len() <= 12,
            "residual offset string must stay compact for narrow metric tile: {formatted}"
        );
    }

    // 2) Adaptive monotonic baseline delta formatting across all magnitudes
    assert_eq!(format_monotonic_baseline_delta_ns(0), "0.0 ms");
    assert_eq!(format_monotonic_baseline_delta_ns(42_500_000), "+42.5 ms");
    assert_eq!(format_monotonic_baseline_delta_ns(-3_200_000_000), "-3.2 s");
    assert_eq!(
        format_monotonic_baseline_delta_ns(1_800_000_000_000),
        "+30.0 min"
    );
    assert_eq!(
        format_monotonic_baseline_delta_ns(142_962_580_948_500),
        "+39.7 h"
    );
    assert_eq!(
        format_monotonic_baseline_delta_ns(-142_962_580_948_500),
        "-39.7 h"
    );
    assert_eq!(
        format_monotonic_baseline_delta_ns(400_000_000_000_000),
        "+4.6 d"
    );

    // 3) Drift formatter stays compact even for large abnormal values
    assert_eq!(format_clock_drift_ms(0.0), "0.00 ms");
    assert_eq!(format_clock_drift_ms(0.42), "+0.42 ms");
    assert_eq!(format_clock_drift_ms(-1.5), "-1.50 ms");
    assert_eq!(format_clock_drift_ms(2_500.0), "+2.50 s");

    // 4) Bilingual monotonic baseline aligned sub-notice (zero CJK in English, concise, non-truncating)
    let delta = format_monotonic_baseline_delta_ns(142_962_580_948_500);
    let zh = i18n::format_monotonic_baseline_aligned_notice(UiLocale::ZhCn, &delta);
    let en = i18n::format_monotonic_baseline_aligned_notice(UiLocale::En, &delta);
    assert_eq!(zh, "单调基线已对齐（开机差 +39.7 h）");
    assert_eq!(en, "Monotonic baseline aligned (Δ +39.7 h)");
    assert!(!contains_cjk(&en), "En monotonic notice contains CJK: {en}");

    // 5) tracking_view.rs renders residual_offset_ns (with — when unsynced) and full-width baseline notice
    let tracking_src = include_str!("../src/ui/tracking_view.rs");
    assert!(tracking_src.contains("format_clock_residual_offset_ns(t.residual_offset_ns)"));
    assert!(tracking_src.contains("format_monotonic_baseline_delta_ns("));
    assert!(tracking_src.contains("format_monotonic_baseline_aligned_notice("));
    assert!(
        !tracking_src.contains("t.ntp_offset_ns as f64 / 1_000_000.0"),
        "tracking_view.rs must NOT format raw uptime ntp_offset_ns directly in ms"
    );
}

#[test]
fn qa_r1_bilingual_truncation_and_orphan_wrap_guardrails() {
    use pico_gui::i18n::{self, TextKey, tr};

    let tracking_src = include_str!("../src/ui/tracking_view.rs");
    let support_src = include_str!("../src/ui/support_view.rs");

    // 1) 追踪与链路底部三卡片采用纵向两行排布且不带 `.truncate()`，避免英文长指标名省略截断
    let chip_fn = tracking_src
        .split("fn feature_status_chip(")
        .nth(1)
        .expect("feature_status_chip must exist");
    assert!(
        chip_fn.contains("v_flex()"),
        "feature_status_chip must use vertical v_flex layout"
    );
    assert!(
        !chip_fn.contains(".truncate()"),
        "feature_status_chip must not truncate feature labels in 3-col grid"
    );

    // 2) 帮助中心第 1 张卡片副标题不带 `.truncate()`，且英文兜底文案紧凑无截断
    assert!(
        !support_src.contains(".truncate()"),
        "support_view card subtitles must not truncate"
    );
    let docs_en = i18n::format_docs_dir_label(
        UiLocale::En,
        tr(UiLocale::En, TextKey::SupportLocalDocsFallback),
    );
    assert!(
        docs_en.len() <= 56 && !pico_ipc::control::contains_cjk(&docs_en),
        "English docs fallback subtitle too long or contains CJK: {docs_en}"
    );

    // 3) 实验室 DP-PCVR 英文副标题单行紧凑，避免末尾 `0)` 孤立折行
    let dp_pcvr_en = i18n::format_lab_dp_pcvr_sub(UiLocale::En, 0);
    assert!(
        dp_pcvr_en.len() <= 84 && !pico_ipc::control::contains_cjk(&dp_pcvr_en),
        "English DP-PCVR subtitle too long or contains CJK: {dp_pcvr_en}"
    );

    // 4) 通用 -> 语言中文副标题单行紧凑，避免末尾孤字折行
    let lang_zh = tr(UiLocale::ZhCn, TextKey::GeneralLanguageSub);
    assert!(
        lang_zh.chars().count() <= 34,
        "Chinese General -> Language subtitle too long (risk of orphan wrap): {lang_zh}"
    );
}

#[test]
fn openxr_steamvr_disabled_gating_and_chinese_error_localization() {
    // 1) 只要无可回滚 SteamVR / 原始配置（can_rollback == false），无论当前是否已激活 PICO XR，
    //    SteamVR 选项均统一置灰禁用，PICO XR 保持可选；can_rollback == true 时 SteamVR 正常可点
    let no_rollback = OpenXrRuntimeActivationView {
        can_rollback: false,
        ..OpenXrRuntimeActivationView::default()
    };
    let with_rollback = OpenXrRuntimeActivationView {
        can_rollback: true,
        ..OpenXrRuntimeActivationView::default()
    };
    assert!(no_rollback.is_choice_disabled(OpenXrRuntimeChoice::SteamXr));
    assert!(!no_rollback.is_choice_disabled(OpenXrRuntimeChoice::OpenXr));
    assert!(!with_rollback.is_choice_disabled(OpenXrRuntimeChoice::SteamXr));
    assert!(!with_rollback.is_choice_disabled(OpenXrRuntimeChoice::OpenXr));

    // 2) OpenXR 运行时切换失败报错（含 SetSystemOpenXrRuntime 与 UpdateStreamingSettings 两路前缀）
    //    在简体中文模式下全部翻译为自然中文，不再裸露英文原文或双重前缀
    for raw_err in [
        "OpenXR runtime validation failed: SteamVR OpenXR manifest path is not configured",
        "failed to switch OpenXR runtime and rolled back: OpenXR runtime validation failed: SteamVR OpenXR manifest path is not configured",
        "OpenXR runtime validation failed: SteamVR OpenXR runtime not detected and no previous active_runtime.json available to restore",
        "failed to switch OpenXR runtime and rolled back: OpenXR runtime validation failed: SteamVR OpenXR runtime not detected",
        "OpenXR runtime validation failed: SteamVR OpenXR manifest does not exist: /tmp/steamxr_linux64.json",
        "OpenXR runtime validation failed: OpenXR shared library does not exist: /tmp/vrclient.so",
        "OpenXR runtime validation failed: manifest library_path mismatch: expected /a.so, got /b.so",
        "OpenXR manifest JSON validation failed: EOF while parsing a value at line 1 column 0",
        "OpenXR runtime I/O error: Permission denied (os error 13)",
    ] {
        let client_err = ControlClientError::ServerRejected(raw_err.to_owned());
        let zh_detail = i18n::control_client_error_message(UiLocale::ZhCn, &client_err);
        let zh_modal = i18n::format_openxr_failed_body(UiLocale::ZhCn, &zh_detail);
        let zh_apply = i18n::format_settings_apply_err(UiLocale::ZhCn, &zh_detail);
        let zh_last = i18n::format_last_switch_error(UiLocale::ZhCn, raw_err);
        for rendered in [&zh_detail, &zh_modal, &zh_apply, &zh_last] {
            assert!(
                !rendered.contains("OpenXR runtime validation failed"),
                "Chinese OpenXR error must not leak raw English prefix: {rendered}"
            );
            assert!(
                !rendered.contains("failed to switch OpenXR runtime"),
                "Chinese OpenXR error must not leak UpdateStreamingSettings English wrapper: {rendered}"
            );
            assert!(
                !rendered.contains("SteamVR OpenXR manifest path is not configured"),
                "Chinese OpenXR error must not leak raw English message: {rendered}"
            );
            assert!(
                !rendered.contains("后台拒绝请求："),
                "Chinese OpenXR error must not wrap raw OpenXR error with redundant rejection prefix: {rendered}"
            );
        }
        let en_modal = i18n::format_openxr_failed_body(UiLocale::En, raw_err);
        assert!(
            !pico_ipc::control::contains_cjk(&en_modal),
            "English OpenXR modal error must contain zero CJK: {en_modal}"
        );
    }
}

#[test]
fn openxr_readonly_diagnostics_mismatch_repair_and_disabled_selection_guardrails() {
    use std::path::Path;

    let oxr_view = |is_pico_active: bool,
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

    // 1) 无 SteamVR（can_rollback == false）且尚未配置（preferred_runtime == None）或偏好被禁用 SteamXr 时：
    //    被置灰禁用的 SteamVR 行绝不带勾选标记，触发器与诊断摘要在未激活 PICO XR 时显示「未设置 / Not Set」
    let unconfigured_no_steam = oxr_view(false, false, None, false);
    assert!(!unconfigured_no_steam.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert!(!unconfigured_no_steam.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr));
    assert!(unconfigured_no_steam.is_unconfigured_display(true));
    assert_eq!(
        i18n::format_openxr_dropdown_trigger_label(UiLocale::ZhCn, true, &unconfigured_no_steam),
        "未设置"
    );
    assert_eq!(
        i18n::format_openxr_dropdown_trigger_label(UiLocale::En, true, &unconfigured_no_steam),
        "Not Set"
    );
    assert_eq!(
        i18n::format_openxr_summary(UiLocale::ZhCn, true, &unconfigured_no_steam),
        "当前默认选项：未设置 · 支持一键回滚：否"
    );
    assert_eq!(
        i18n::format_openxr_summary(UiLocale::En, true, &unconfigured_no_steam),
        "Current default: Not Set · Rollback available: No"
    );

    // 1b) 本机已安装 SteamVR（can_rollback == true），但磁盘 active_runtime.json 缺失或指向第三方（如 Monado），
    //     且用户从未显式落盘指定过 OpenXR 运行时（preferred_runtime == None）：
    //     触发器与诊断摘要统一展示「未设置 / Not Set」，下拉两项均不打勾，且诊断卡片绝不误报不一致！
    let unconfigured_with_steam_installed = oxr_view(false, false, None, true);
    assert!(unconfigured_with_steam_installed.is_unconfigured_display(true));
    assert!(
        !unconfigured_with_steam_installed.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr)
    );
    assert!(
        !unconfigured_with_steam_installed.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr)
    );
    assert_eq!(
        i18n::format_openxr_summary(UiLocale::ZhCn, true, &unconfigured_with_steam_installed),
        "当前默认选项：未设置 · 支持一键回滚：是"
    );
    assert_eq!(
        unconfigured_with_steam_installed.mismatch_repair_target(true),
        None,
        "unconfigured preferred_runtime=None with missing/3rd-party active_runtime.json must not report false mismatch"
    );

    // 后台离线时不将默认快照误判为「未设置」，双语标签直观标明外部 SteamVR（停用 PICO XR）
    assert!(!unconfigured_no_steam.is_unconfigured_display(false));
    assert_eq!(
        i18n::format_openxr_dropdown_trigger_label(UiLocale::ZhCn, false, &unconfigured_no_steam),
        "外部 SteamVR（停用 PICO XR）"
    );
    assert_eq!(
        i18n::format_openxr_dropdown_trigger_label(UiLocale::En, false, &unconfigured_no_steam),
        "External SteamVR (Disable PICO XR)"
    );

    // 激活 PICO XR 或磁盘真实指向有效 SteamVR 时正常展示对应勾选与标签
    let active_pico_no_steam = oxr_view(true, false, Some(OpenXrRuntimeChoice::OpenXr), false);
    let active_steamvr = oxr_view(false, true, None, true);
    assert!(active_pico_no_steam.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr));
    assert!(active_steamvr.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert_eq!(
        i18n::format_openxr_summary(UiLocale::ZhCn, true, &active_pico_no_steam),
        "当前默认选项：PICO XR · 支持一键回滚：否"
    );
    assert_eq!(
        i18n::format_openxr_summary(UiLocale::ZhCn, true, &active_steamvr),
        "当前默认选项：外部 SteamVR（停用 PICO XR） · 支持一键回滚：是"
    );
    assert_eq!(
        i18n::format_openxr_summary(UiLocale::En, true, &active_steamvr),
        "Current default: External SteamVR (Disable PICO XR) · Rollback available: Yes"
    );

    // 1c) xrizer 诊断只读文案覆盖：离线 / 未检测到 / 已接管 / 已检测但未接管，且英文零 CJK
    let xrizer_absent = oxr_view(true, false, Some(OpenXrRuntimeChoice::OpenXr), false);
    let xrizer_active = OpenXrRuntimeActivationView {
        xrizer_detected_path: Some("/opt/xrizer".to_owned()),
        is_xrizer_active: true,
        openvr_active_runtime_path: Some("/opt/xrizer".to_owned()),
        ..xrizer_absent.clone()
    };
    let xrizer_detected_inactive = OpenXrRuntimeActivationView {
        xrizer_detected_path: Some("/opt/xrizer".to_owned()),
        is_xrizer_active: false,
        openvr_active_runtime_path: Some(
            "/home/u/.local/share/Steam/steamapps/common/SteamVR".to_owned(),
        ),
        ..xrizer_absent.clone()
    };
    let xrizer_uninstalled_pending_restore = OpenXrRuntimeActivationView {
        is_pico_active: false,
        is_steamvr_active: true,
        preferred_runtime: Some(OpenXrRuntimeChoice::SteamXr),
        can_rollback: true,
        xrizer_detected_path: None,
        is_xrizer_active: false,
        has_pending_openvr_restore: true,
        ..OpenXrRuntimeActivationView::default()
    };
    for (online_flag, sample) in [
        (false, &xrizer_absent),
        (true, &xrizer_absent),
        (true, &xrizer_active),
        (true, &xrizer_detected_inactive),
        (true, &xrizer_uninstalled_pending_restore),
    ] {
        let zh = i18n::format_xrizer_compat_status(UiLocale::ZhCn, online_flag, sample);
        let en = i18n::format_xrizer_compat_status(UiLocale::En, online_flag, sample);
        assert!(!zh.trim().is_empty());
        assert!(!en.trim().is_empty());
        assert!(
            !pico_ipc::control::contains_cjk(&en),
            "English xrizer diagnostic status must contain zero CJK: {en}"
        );
    }
    assert!(
        i18n::format_xrizer_compat_status(
            UiLocale::ZhCn,
            true,
            &xrizer_uninstalled_pending_restore
        )
        .contains("尚未还原")
    );
    let zh_pending_mismatch =
        i18n::format_openxr_mismatch_notice(UiLocale::ZhCn, &xrizer_uninstalled_pending_restore);
    let en_pending_mismatch =
        i18n::format_openxr_mismatch_notice(UiLocale::En, &xrizer_uninstalled_pending_restore);
    assert!(zh_pending_mismatch.contains("尚未还原"));
    assert!(!pico_ipc::control::contains_cjk(&en_pending_mismatch));
    assert!(
        i18n::format_xrizer_compat_status(UiLocale::ZhCn, true, &xrizer_absent)
            .contains("未检测到")
    );
    assert!(
        i18n::format_xrizer_compat_status(UiLocale::ZhCn, true, &xrizer_active)
            .contains("已自动接管（/opt/xrizer）")
    );

    // 2) 系统与诊断 OpenXR 卡片：一致、未配置或离线时纯只读（None），仅在磁盘实际指向与已落盘配置不一致时暴露重写修复目标
    for (online, view) in [
        (
            false,
            oxr_view(false, false, Some(OpenXrRuntimeChoice::OpenXr), false),
        ),
        (
            false,
            oxr_view(true, false, Some(OpenXrRuntimeChoice::SteamXr), true),
        ),
        (
            true,
            oxr_view(true, false, Some(OpenXrRuntimeChoice::OpenXr), false),
        ),
        (true, oxr_view(true, false, None, true)),
        (true, oxr_view(false, false, None, false)),
        (true, oxr_view(false, false, None, true)),
        (true, oxr_view(false, true, None, true)),
        (
            true,
            oxr_view(false, true, Some(OpenXrRuntimeChoice::SteamXr), true),
        ),
        (
            true,
            oxr_view(false, false, Some(OpenXrRuntimeChoice::SteamXr), false),
        ),
    ] {
        assert_eq!(
            view.mismatch_repair_target(online),
            None,
            "consistent/unconfigured/offline state ({online}, {view:?}) must stay strictly read-only"
        );
    }

    // 已配置 PICO XR 但磁盘缺失/非 PICO -> 重写修复为 OpenXr
    assert_eq!(
        oxr_view(false, false, Some(OpenXrRuntimeChoice::OpenXr), false)
            .mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::OpenXr)
    );
    // 已显式落盘配置 SteamVR 且本机有 SteamVR（can_rollback == true），但磁盘被外部删除或改为第三方（如 Monado）-> 重写修复为 SteamXr
    let configured_steam_missing_disk =
        oxr_view(false, false, Some(OpenXrRuntimeChoice::SteamXr), true);
    assert!(!configured_steam_missing_disk.is_unconfigured_display(true));
    assert_eq!(
        configured_steam_missing_disk.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    // 配置 SteamVR 但磁盘指向 PICO（有 SteamVR vs 无 SteamVR）
    assert_eq!(
        oxr_view(true, false, Some(OpenXrRuntimeChoice::SteamXr), true)
            .mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    assert_eq!(
        oxr_view(true, false, Some(OpenXrRuntimeChoice::SteamXr), false)
            .mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::OpenXr)
    );

    for view in [
        oxr_view(false, false, Some(OpenXrRuntimeChoice::OpenXr), false),
        configured_steam_missing_disk,
        oxr_view(true, false, Some(OpenXrRuntimeChoice::SteamXr), true),
        oxr_view(true, false, Some(OpenXrRuntimeChoice::SteamXr), false),
    ] {
        let zh_notice = i18n::format_openxr_mismatch_notice(UiLocale::ZhCn, &view);
        let en_notice = i18n::format_openxr_mismatch_notice(UiLocale::En, &view);
        assert!(!zh_notice.trim().is_empty());
        assert!(!en_notice.trim().is_empty());
        assert!(
            !pico_ipc::control::contains_cjk(&en_notice),
            "English OpenXR mismatch notice must contain zero CJK: {en_notice}"
        );
    }

    // 3) UI 源码护栏：系统与诊断页已移除常驻重复切换按钮，仅保留只读诊断与异常失步重写修复入口
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let diag_src = fs::read_to_string(manifest_dir.join("src/ui/system_diag_view.rs")).unwrap();
    for removed in [
        "btn-sys-switch-oxr",
        "switch_system_openxr_runtime",
        "BtnActivatePicoOpenXr",
        "BtnRollbackOpenXr",
        "BtnSwitchSteamVr",
        "runtime_switch_feedback",
    ] {
        assert!(
            !diag_src.contains(removed),
            "system_diag_view.rs must not contain removed duplicate switch control {removed}"
        );
    }
    for required in [
        "alert-sys-oxr-err",
        "alert-sys-oxr-mismatch",
        "btn-sys-repair-oxr",
        "oxr.mismatch_repair_target(",
        "format_xrizer_compat_status(",
    ] {
        assert!(
            diag_src.contains(required),
            "system_diag_view.rs must retain read-only diagnostic / mismatch repair hook {required}"
        );
    }
    let settings_src = fs::read_to_string(manifest_dir.join("src/ui/settings_view.rs")).unwrap();
    assert!(settings_src.contains("oxr.is_choice_selected("));
    assert!(settings_src.contains("format_openxr_dropdown_trigger_label("));
    assert!(settings_src.contains("runtime_choice_label(locale, choice)"));
}

#[test]
fn settings_per_field_sync_merge_and_unique_dropdown_scroll_ids() {
    use pico_ipc::control::COLOR_MODE_NONE_LINKED_UI_GAMMA;
    use std::path::Path;

    // 1) 单字段防抖期间：仅保留正在防抖的字段，其余串流字段与连接策略实时合入后台快照
    let mut form = SettingsFormState::from_daemon_state(&DaemonStateView::default());
    form.set_desktop_sharpen_pct(80).unwrap();
    let seq = form.schedule_debounced_streaming();

    let mut remote = DaemonStateView::default();
    remote.streaming_settings.desktop_sharpen_pct = 10;
    remote.streaming_settings.audio_output = AudioOutputMode::Hmd;
    remote.connect_policy.auto_km_reverse_control = true;
    form.sync_from_daemon(&remote);

    assert_eq!(form.draft_streaming.desktop_sharpen_pct, 80);
    assert_eq!(form.draft_streaming.audio_output, AudioOutputMode::Hmd);
    assert!(form.draft_policy.auto_km_reverse_control);

    let cmd = form
        .consume_debounced_streaming(seq)
        .unwrap()
        .expect("防抖到期应发出合并后的配置");
    match cmd {
        ControlCommand::UpdateStreamingSettings(ref s) => {
            assert_eq!(s.desktop_sharpen_pct, 80);
            assert_eq!(s.audio_output, AudioOutputMode::Hmd);
        }
        other => panic!("unexpected command: {other:?}"),
    }
    let w_sharpen = form.begin_tracked_write();
    form.finish_tracked_streaming_write_ok(w_sharpen, form.draft_streaming.clone());

    // 2) 多请求并发在途 + 防抖：单请求失败回滚仅还原其自身负责且无后续覆盖的字段
    form.apply_streaming_immediate(|s| s.game_asw = true)
        .unwrap();
    let w_asw = form.begin_tracked_write();

    form.apply_policy_immediate(|p| p.confirm_wireless_connect = false)
        .unwrap();
    let w_policy = form.begin_tracked_write();

    form.set_game_sharpen_pct(62).unwrap();
    let _seq2 = form.schedule_debounced_streaming();

    let mut remote2 = remote.clone();
    remote2.streaming_settings.desktop_sharpen_pct = 80;
    remote2.streaming_settings.game_asw = false;
    remote2.streaming_settings.game_sharpen_pct = 75;
    remote2.streaming_settings.game_hand_tracking = true;
    remote2.connect_policy.confirm_wireless_connect = true;
    form.sync_from_daemon(&remote2);

    assert!(form.draft_streaming.game_asw);
    assert_eq!(form.draft_streaming.game_sharpen_pct, 62);
    assert!(form.draft_streaming.game_hand_tracking);
    assert!(!form.draft_policy.confirm_wireless_connect);

    form.finish_tracked_write_err(w_asw, "timeout", true);
    assert!(!form.draft_streaming.game_asw);
    assert_eq!(form.draft_streaming.game_sharpen_pct, 62);
    assert!(!form.draft_policy.confirm_wireless_connect);

    form.finish_tracked_policy_write_ok(w_policy, form.draft_policy.clone());

    // 3) ColorMode::None 联动伽马 1.11 在途期间不被旧快照冲回旧值
    form.apply_streaming_immediate(|s| {
        s.game_color_mode = ColorMode::None;
        s.game_gamma_ui = COLOR_MODE_NONE_LINKED_UI_GAMMA;
    })
    .unwrap();
    let w_color = form.begin_tracked_write();
    form.sync_from_daemon(&remote2);
    assert_eq!(form.draft_streaming.game_color_mode, ColorMode::None);
    assert!((form.draft_streaming.game_gamma_ui - COLOR_MODE_NONE_LINKED_UI_GAMMA).abs() < 1e-9);
    form.finish_tracked_streaming_write_ok(w_color, form.draft_streaming.clone());

    // 4) 下拉 Popover 滚动容器 ID 唯一，不再重复复用 popover-game-res-scroll
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let settings_src = fs::read_to_string(manifest_dir.join("src/ui/settings_view.rs")).unwrap();
    assert_eq!(
        settings_src.matches("\"popover-game-res-scroll\"").count(),
        1
    );
    assert_eq!(
        settings_src
            .matches("\"popover-game-face-tracking-scroll\"")
            .count(),
        1
    );

    // 5) 在途写尚未落地时改回原 committed 值（A -> B -> A）：第 2 次必须照常发出覆盖写并保持锁定，防止首笔快照把草稿冲回 B
    let mut aba = SettingsFormState::from_daemon_state(&DaemonStateView::default());
    assert!(!aba.committed_streaming.game_asw);
    assert!(aba.committed_policy.confirm_wireless_connect);
    assert_eq!(aba.committed_streaming.desktop_sharpen_pct, 0);

    // 5a) 串流立即开关 false -> true -> false
    assert!(
        aba.apply_streaming_immediate(|s| s.game_asw = true)
            .unwrap()
            .is_some()
    );
    let applied_b = aba.draft_streaming.clone();
    let w1 = aba.begin_tracked_write();
    let revert_cmd = aba
        .apply_streaming_immediate(|s| s.game_asw = false)
        .unwrap()
        .expect("首笔写仍在途时切回原 committed 值必须继续发出覆盖写命令");
    let applied_a = aba.draft_streaming.clone();
    let w2 = aba.begin_tracked_write();
    if let ControlCommand::UpdateStreamingSettings(s) = revert_cmd {
        assert!(!s.game_asw);
    } else {
        panic!("expected UpdateStreamingSettings");
    }

    // 首笔完成并收到后台 StateSnapshot(B)：因 w2 仍在途锁住 game_asw，草稿绝不被冲回 true
    aba.finish_tracked_streaming_write_ok(w1, applied_b.clone());
    assert!(
        !aba.committed_streaming.game_asw,
        "存在更新的在途 w2 时，w1 完成不应提前改写同字段 committed"
    );
    let mut snap_b = DaemonStateView::default();
    snap_b.streaming_settings.game_asw = true;
    aba.sync_from_daemon(&snap_b);
    assert!(!aba.draft_streaming.game_asw);

    aba.finish_tracked_streaming_write_ok(w2, applied_a);
    let snap_a = DaemonStateView::default();
    aba.sync_from_daemon(&snap_a);
    assert!(!aba.draft_streaming.game_asw);

    // 5b) 连接策略立即开关 true -> false -> true，以及完成回调乱序（w_pol2 先于 w_pol1 完成）
    assert!(
        aba.apply_policy_immediate(|p| p.confirm_wireless_connect = false)
            .is_some()
    );
    let pol_b = aba.draft_policy.clone();
    let w_pol1 = aba.begin_tracked_write();
    assert!(
        aba.apply_policy_immediate(|p| p.confirm_wireless_connect = true)
            .is_some(),
        "连接策略首笔写仍在途时切回原值不可被短路丢弃"
    );
    let pol_a = aba.draft_policy.clone();
    let w_pol2 = aba.begin_tracked_write();
    aba.finish_tracked_policy_write_ok(w_pol2, pol_a);
    assert!(aba.committed_policy.confirm_wireless_connect);
    aba.finish_tracked_policy_write_ok(w_pol1, pol_b);
    assert!(
        aba.committed_policy.confirm_wireless_connect,
        "晚到的旧 write_id 完成回调不得把 committed_policy 覆盖回旧值"
    );

    // 5c) 防抖滑块 0 -> 80（已在途）期间拖回 0 触发第 2 次防抖到期
    aba.set_desktop_sharpen_pct(80).unwrap();
    let d_seq1 = aba.schedule_debounced_streaming();
    assert!(aba.consume_debounced_streaming(d_seq1).unwrap().is_some());
    let sharpen_80 = aba.draft_streaming.clone();
    let w_sh1 = aba.begin_tracked_write();

    aba.set_desktop_sharpen_pct(0).unwrap();
    let d_seq2 = aba.schedule_debounced_streaming();
    let revert_slider_cmd = aba
        .consume_debounced_streaming(d_seq2)
        .unwrap()
        .expect("首笔滑块写仍在途时拖回原值 0 防抖到期必须继续下发");
    let sharpen_0 = aba.draft_streaming.clone();
    let w_sh2 = aba.begin_tracked_write();
    if let ControlCommand::UpdateStreamingSettings(s) = revert_slider_cmd {
        assert_eq!(s.desktop_sharpen_pct, 0);
    } else {
        panic!("expected UpdateStreamingSettings");
    }
    // 模拟 w_sh2 先成功、w_sh1 晚到报错：晚到的旧失败回调不得把已成功的 0 回滚掉
    aba.finish_tracked_streaming_write_ok(w_sh2, sharpen_0);
    aba.finish_tracked_write_err(w_sh1, "late error", true);
    let _ = sharpen_80;
    assert_eq!(aba.draft_streaming.desktop_sharpen_pct, 0);

    // 6) 离线瞬间写入 debounced_mask 但未发起 schedule_debounced_streaming 时，重连 sync_from_daemon 必须清空残留位
    let mut offline_form = SettingsFormState::from_daemon_state(&DaemonStateView::default());
    offline_form.set_desktop_sharpen_pct(77).unwrap();
    assert!(offline_form.pending_debounce_seq.is_none());
    offline_form.sync_from_daemon(&DaemonStateView::default());
    assert_eq!(offline_form.draft_streaming.desktop_sharpen_pct, 0);
    // 随后编辑另一字段防抖期间，后台推送 desktop_sharpen_pct = 65 不得被之前离线残留位误锁
    offline_form.set_game_sharpen_pct(40).unwrap();
    let _seq_online = offline_form.schedule_debounced_streaming();
    let mut remote_after_reconnect = DaemonStateView::default();
    remote_after_reconnect
        .streaming_settings
        .desktop_sharpen_pct = 65;
    offline_form.sync_from_daemon(&remote_after_reconnect);
    assert_eq!(
        offline_form.draft_streaming.desktop_sharpen_pct, 65,
        "重连同步后不应残留旧防抖锁定位"
    );
    assert_eq!(offline_form.draft_streaming.game_sharpen_pct, 40);

    // 7) UI 下发入口守护：立即提交与防抖到期消费前必须调用 reconcile_settings_with_latest_ipc 预合并最新后台快照
    let mod_src = fs::read_to_string(manifest_dir.join("src/ui/mod.rs")).unwrap();
    for needle in [
        "self.reconcile_settings_with_latest_ipc();\n        match self.settings.apply_streaming_immediate",
        "self.reconcile_settings_with_latest_ipc();\n        if let Some(cmd) = self.settings.apply_policy_immediate",
        "view.reconcile_settings_with_latest_ipc();\n                match view.settings.consume_debounced_streaming",
    ] {
        assert!(
            mod_src.contains(needle),
            "ui/mod.rs must pre-reconcile ipc.latest_state() before building outbound command: missing `{needle}`"
        );
    }
}
