use pico_gui::i18n::{self};
use pico_gui::state::{NavPage, SettingsSubTab};
use pico_ipc::control::UiLocale;

use super::harness::{contains_cjk, read_module_sources};

// =============================================================================
// 10. 原生 Windows PICO Connect v20.6.7.8 逐页对齐与设置子 Tab 路由专项护栏测试
// =============================================================================

#[test]
fn windows_native_pages_strict_alignment_guardrails_and_settings_subtab_routes() {
    use pico_gui::lifecycle::resolve_initial_route_full_env;
    use pico_gui::state::{InitialGuiRoute, resolve_initial_route_full};
    use std::path::Path;

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let settings_src = read_module_sources(
        manifest_dir,
        "src/ui/settings_view.rs",
        "src/ui/settings_view",
    );
    let conn_src = read_module_sources(
        manifest_dir,
        "src/ui/connection_view.rs",
        "src/ui/connection_view",
    );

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
    let tracking_src = include_str!("../../src/ui/tracking_view.rs");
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

    let tracking_src = include_str!("../../src/ui/tracking_view.rs");
    let support_src = include_str!("../../src/ui/support_view.rs");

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
