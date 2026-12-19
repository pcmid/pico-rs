use std::fs;
use std::os::unix::fs::PermissionsExt;

use std::path::PathBuf;
use std::time::Duration;

use pico_gui::agent_launcher::AgentLaunchError;
use pico_gui::export::export_local_diagnostic_logs;
use pico_gui::i18n::{self, ALL_TEXT_KEYS, CapabilityMissingReason, VrCodecDisabledReason, tr};
use pico_gui::ipc_client::ControlClientError;
use pico_gui::prefs::GuiPreferencesStore;
use pico_gui::state::{
    ActiveHeadsetRisk, AgentNoticeKind, LogSubscriptionController, LogViewerState, NavPage,
    PcNetworkKind, SettingsSubTab, StopAgentRiskInfo, SystemDiagSubTab, TOAST_DURATION_MS,
    ToastNotification, resolve_initial_route,
};
use pico_ipc::control::{
    ActiveStreamingMode, AudioOutputMode, AuthorizedSessionView, ColorMode, ConnectionStateView,
    ControlCommand, DaemonStateView, DiagnosticLogEntry, DiagnosticLogLevel, DiscoveredHeadsetView,
    FaceTrackingPreset, ManualPeerEndpointError, StreamingSettings, UiLanguagePreference, UiLocale,
    VrCodecPreference, VrResolutionPreset,
};
use pico_ipc::time::{MonotonicNs, WallUnixMs};

use super::harness::contains_cjk;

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
