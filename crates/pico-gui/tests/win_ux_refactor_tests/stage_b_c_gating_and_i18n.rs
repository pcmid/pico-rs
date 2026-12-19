use std::fs;

use pico_gui::i18n::{self, tr};
use pico_gui::state::{NavPage, SettingsFormState, SystemDiagSubTab, resolve_initial_route};
use pico_ipc::control::{ControlCommand, DaemonStateView, HostCapabilities, UiLocale};

use super::harness::{contains_cjk, read_module_sources};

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
    let settings_src = read_module_sources(
        manifest_dir,
        "src/ui/settings_view.rs",
        "src/ui/settings_view",
    );
    assert!(settings_src.contains("sw-general-auto-km"));
    assert!(settings_src.contains("gates.host_input_capture.available"));
    assert!(!settings_src.contains("sw-desktop-host-input-capture"));
    assert!(!settings_src.contains("sw-desktop-remote-input"));
    assert!(!settings_src.contains("popover-host-capture-edge"));
    assert!(!settings_src.contains("ButtonCustomVariant"));

    let conn_src = read_module_sources(
        manifest_dir,
        "src/ui/connection_view.rs",
        "src/ui/connection_view",
    );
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
    let i18n_src = read_module_sources(manifest_dir, "src/i18n.rs", "src/i18n");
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
    let settings_src = read_module_sources(
        manifest_dir,
        "src/ui/settings_view.rs",
        "src/ui/settings_view",
    );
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
