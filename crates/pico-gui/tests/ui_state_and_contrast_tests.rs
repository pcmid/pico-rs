use std::fs;
use std::path::Path;

use gpui_kit::{Hsla, Rgba};
use pico_gui::state::{AgentServiceStatus, NavPage};
use pico_gui::ui::logs_view::{
    logs_subscription_badge_for_service_locale, logs_subscription_badge_state_for_locale,
};
use pico_gui::ui::theme::{
    NativeButton, NativeButtonKind, NativePalette, SemanticPalette, StatusTone, composite_over,
    is_dark_background, relative_luminance, srgb_hex, wcag_contrast_ratio,
};
use pico_gui::ui::tracking_view::{
    hmd_link_badge_for_service_locale, hmd_link_badge_state_for_locale,
    openxr_runtime_badge_for_service_locale, openxr_runtime_badge_state_for_locale,
    tracking_header_badge_for_service_locale, tracking_header_badge_state_for_locale,
};
use pico_gui::ui::{
    CONNECTED_PANEL_MAX_W_PX, SIDEBAR_WIDTH_PX, STANDARD_PAGE_MAX_W_PX, page_max_width_px,
};
use pico_ipc::control::{DiagnosticLogLevel, UiLocale};

const MIN_WCAG_TARGET_CONTRAST: f64 = 5.5;
const MIN_WCAG_CONTROL_BORDER_CONTRAST: f64 = 3.0;

fn blend_hex_over(fg_hex: u32, alpha: f32, bg_hex: u32) -> Hsla {
    let mut fg = srgb_hex(fg_hex).to_rgb();
    fg.a = alpha;
    let bg = srgb_hex(bg_hex).to_rgb();
    composite_over(fg, bg).into()
}

fn cjk_weighted_width(text: &str) -> f64 {
    text.chars()
        .map(|ch| if ch.is_ascii() { 0.55 } else { 1.0 })
        .sum()
}

#[test]
fn diagnostic_views_never_display_green_online_badges_when_daemon_offline() {
    // tracking_view: 离线时遥测徽标、OpenXR 徽标与 HMD 徽标均绝不展示绿色在线态（中英双语覆盖）
    assert_eq!(
        tracking_header_badge_state_for_locale(false, 1280, UiLocale::ZhCn),
        (StatusTone::Warning, "后台离线".to_owned())
    );
    assert_eq!(
        tracking_header_badge_state_for_locale(false, 0, UiLocale::En),
        (StatusTone::Warning, "Daemon Offline".to_owned())
    );
    assert_eq!(
        tracking_header_badge_state_for_locale(true, 0, UiLocale::ZhCn),
        (StatusTone::Neutral, "等待位姿遥测".to_owned())
    );
    assert_eq!(
        tracking_header_badge_state_for_locale(true, 42, UiLocale::ZhCn),
        (StatusTone::Success, "实时遥测中 · 累计 42 帧".to_owned())
    );

    assert_eq!(
        openxr_runtime_badge_state_for_locale(false, true, false, UiLocale::ZhCn),
        (StatusTone::Warning, "后台离线 · 状态待同步")
    );
    assert_eq!(
        openxr_runtime_badge_state_for_locale(true, true, false, UiLocale::ZhCn),
        (StatusTone::Success, "已激活 PICO OpenXR")
    );
    assert_eq!(
        openxr_runtime_badge_state_for_locale(true, false, true, UiLocale::ZhCn),
        (StatusTone::Danger, "未激活 PICO OpenXR")
    );
    assert_eq!(
        openxr_runtime_badge_state_for_locale(true, false, false, UiLocale::ZhCn),
        (StatusTone::Neutral, "未激活 PICO OpenXR")
    );

    assert_eq!(
        hmd_link_badge_state_for_locale(false, true, UiLocale::ZhCn),
        (StatusTone::Warning, "后台离线")
    );
    assert_eq!(
        hmd_link_badge_state_for_locale(true, true, UiLocale::ZhCn),
        (StatusTone::Success, "在线")
    );
    assert_eq!(
        hmd_link_badge_state_for_locale(true, false, UiLocale::ZhCn),
        (StatusTone::Neutral, "离线")
    );
    assert_eq!(
        hmd_link_badge_state_for_locale(true, true, UiLocale::En),
        (StatusTone::Success, "Online")
    );

    // logs_view: 离线时提示暂停订阅；在线时按订阅级别区分语义色调
    for level in [
        DiagnosticLogLevel::Error,
        DiagnosticLogLevel::Warn,
        DiagnosticLogLevel::Info,
        DiagnosticLogLevel::Debug,
        DiagnosticLogLevel::Trace,
    ] {
        assert_eq!(
            logs_subscription_badge_state_for_locale(false, level, UiLocale::ZhCn),
            (StatusTone::Warning, "后台离线 · 暂停订阅".to_owned())
        );
    }
    assert_eq!(
        logs_subscription_badge_state_for_locale(true, DiagnosticLogLevel::Warn, UiLocale::ZhCn),
        (StatusTone::Neutral, "当前订阅级别：WARN".to_owned())
    );
    assert_eq!(
        logs_subscription_badge_state_for_locale(true, DiagnosticLogLevel::Info, UiLocale::ZhCn),
        (StatusTone::Info, "当前订阅级别：INFO".to_owned())
    );
    assert_eq!(
        logs_subscription_badge_state_for_locale(true, DiagnosticLogLevel::Debug, UiLocale::ZhCn),
        (StatusTone::Warning, "当前订阅级别：DEBUG".to_owned())
    );
    assert_eq!(
        logs_subscription_badge_state_for_locale(true, DiagnosticLogLevel::Trace, UiLocale::ZhCn),
        (StatusTone::Warning, "当前订阅级别：TRACE".to_owned())
    );
}

#[test]
fn wcag_formula_matches_standard_and_reproduces_qa_baseline_measurements() {
    assert!(
        (relative_luminance(Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0
        }) - 0.0)
            .abs()
            < 1e-6
    );
    assert!(
        (relative_luminance(Rgba {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 1.0
        }) - 1.0)
            .abs()
            < 1e-6
    );
    assert!((wcag_contrast_ratio(srgb_hex(0x000000), srgb_hex(0xFFFFFF)) - 21.0).abs() < 0.01);
    assert!((wcag_contrast_ratio(srgb_hex(0x78350F), srgb_hex(0x78350F)) - 1.0).abs() < 1e-6);

    // 复核 QA 第 1 轮在亮色主题原图像素采样的旧低对比度数值，确认公式与实测一致
    let old_warn_on_white = wcag_contrast_ratio(srgb_hex(0xEAB308), srgb_hex(0xFFFFFF));
    assert!((old_warn_on_white - 1.92).abs() < 0.03);
    let old_success_pill = wcag_contrast_ratio(srgb_hex(0x22C55E), srgb_hex(0xD8EFE1));
    assert!((old_success_pill - 1.88).abs() < 0.03);
    let old_info_pill = wcag_contrast_ratio(srgb_hex(0x06B6D4), srgb_hex(0x93E3F9));
    assert!((old_info_pill - 1.69).abs() < 0.03);

    // 暗/亮背景判定准确
    assert!(!is_dark_background(srgb_hex(0xFFFFFF)));
    assert!(!is_dark_background(srgb_hex(0xF3F3F3)));
    assert!(is_dark_background(srgb_hex(0x0A0A0A)));
    assert!(is_dark_background(srgb_hex(0x1E293B)));
}

#[test]
fn semantic_palette_exceeds_wcag_aa_target_in_light_and_dark_modes() {
    let modes = [
        ("light", false, 0xFFFFFF_u32, 0xE5E5E5_u32),
        ("dark", true, 0x0A0A0A_u32, 0x262626_u32),
    ];

    for (mode_name, is_dark, page_bg_hex, secondary_hex) in modes {
        let palette = SemanticPalette::for_mode(is_dark);
        let page_bg = srgb_hex(page_bg_hex);
        let sidebar_bg = blend_hex_over(secondary_hex, 0.35, page_bg_hex);
        let card_bg = blend_hex_over(secondary_hex, 0.45, page_bg_hex);
        let modal_card_bg = blend_hex_over(secondary_hex, 0.55, page_bg_hex);
        let footer_bar_bg = blend_hex_over(secondary_hex, 0.65, page_bg_hex);

        // 1) 全部 5 种 StatusTone 胶囊、横幅与内联反馈条 (fg, bg)
        for tone in StatusTone::ALL {
            let (bg, fg, border) = tone.colors_for_mode(is_dark);
            assert!(
                (bg.a - 1.0).abs() < 1e-6
                    && (fg.a - 1.0).abs() < 1e-6
                    && (border.a - 1.0).abs() < 1e-6,
                "{mode_name} 模式下 {tone:?} 应使用不透明实色以避免叠加塌陷"
            );
            let ratio = wcag_contrast_ratio(fg, bg);
            assert!(
                ratio >= MIN_WCAG_TARGET_CONTRAST,
                "{mode_name} 模式 {tone:?} 胶囊/横幅对比度仅 {ratio:.2}:1，低于 {MIN_WCAG_TARGET_CONTRAST}:1"
            );
            let border_on_page = wcag_contrast_ratio(border, page_bg);
            let border_on_fill = wcag_contrast_ratio(border, bg);
            assert!(
                border_on_page >= MIN_WCAG_CONTROL_BORDER_CONTRAST
                    && border_on_fill >= MIN_WCAG_CONTROL_BORDER_CONTRAST,
                "{mode_name} 模式 {tone:?} 控件边界对比度不足：on_page={border_on_page:.2}:1, on_fill={border_on_fill:.2}:1"
            );
        }

        // 2) setting_row 禁用说明文字（Warning.fg）在页面底与 section_card 合成底上的对比度
        let warn_fg = palette.warning.fg;
        for (surface_name, bg) in [("page_bg", page_bg), ("section_card", card_bg)] {
            let ratio = wcag_contrast_ratio(warn_fg, bg);
            assert!(
                ratio >= MIN_WCAG_TARGET_CONTRAST,
                "{mode_name} 模式禁用说明文字在 {surface_name} 上对比度仅 {ratio:.2}:1"
            );
        }

        // 3) 手动 IP 校验报错文字（Danger.fg）在页面底与 section_card 合成底上的对比度
        let danger_fg = palette.danger.fg;
        for (surface_name, bg) in [("page_bg", page_bg), ("section_card", card_bg)] {
            let ratio = wcag_contrast_ratio(danger_fg, bg);
            assert!(
                ratio >= MIN_WCAG_TARGET_CONTRAST,
                "{mode_name} 模式校验报错文字在 {surface_name} 上对比度仅 {ratio:.2}:1"
            );
        }

        // 4) 全部 5 个日志级别文字在日志行背景（theme.background）上的对比度
        for level in [
            DiagnosticLogLevel::Error,
            DiagnosticLogLevel::Warn,
            DiagnosticLogLevel::Info,
            DiagnosticLogLevel::Debug,
            DiagnosticLogLevel::Trace,
        ] {
            let fg = palette.log_level_fg(level);
            let ratio = wcag_contrast_ratio(fg, page_bg);
            assert!(
                ratio >= MIN_WCAG_TARGET_CONTRAST,
                "{mode_name} 模式日志级别 {level:?} 对比度仅 {ratio:.2}:1"
            );
        }

        // 5) 次要说明文字在全部容器底色上的对比度
        for (surface_name, bg) in [
            ("page_bg", page_bg),
            ("sidebar", sidebar_bg),
            ("section_card", card_bg),
            ("modal_card", modal_card_bg),
            ("footer_bar", footer_bar_bg),
            ("neutral_pill", palette.neutral.bg),
        ] {
            let ratio = wcag_contrast_ratio(palette.secondary_text, bg);
            assert!(
                ratio >= MIN_WCAG_TARGET_CONTRAST,
                "{mode_name} 模式次要文字在 {surface_name} 上对比度仅 {ratio:.2}:1"
            );
        }

        // 6) 危险描边按钮文字在静态(20% 边框叠卡片)、悬停与按压底色上的对比度
        let danger_border_rgb = palette.danger.border.to_rgb();
        let danger_outline_idle_bg: Hsla = composite_over(
            Rgba {
                r: danger_border_rgb.r,
                g: danger_border_rgb.g,
                b: danger_border_rgb.b,
                a: 0.20,
            },
            srgb_hex(if is_dark { 0x161616 } else { 0xF3F3F3 }).to_rgb(),
        )
        .into();
        let danger_active_bg = srgb_hex(if is_dark { 0x7F1D1D } else { 0xFECACA });
        for (btn_state, bg) in [
            ("idle", danger_outline_idle_bg),
            ("hover", palette.danger.bg),
            ("active", danger_active_bg),
        ] {
            let ratio = wcag_contrast_ratio(palette.danger.fg, bg);
            assert!(
                ratio >= MIN_WCAG_TARGET_CONTRAST,
                "{mode_name} 模式危险描边按钮({btn_state})对比度仅 {ratio:.2}:1"
            );
        }
    }
}

#[test]
fn native_light_palette_meets_wcag_aa_contrast_standards() {
    let name = "native_light";
    let p = NativePalette::light();
    // 主文字、次文字、三级文字在侧栏、主底色、卡片底色上均应 >= 4.5:1
    for (surf_name, bg) in [
        ("sidebar", p.sidebar_bg),
        ("main_bg", p.main_bg),
        ("card_bg", p.card_bg),
    ] {
        let r_primary = wcag_contrast_ratio(p.text_primary, bg);
        let r_secondary = wcag_contrast_ratio(p.text_secondary, bg);
        let r_tertiary = wcag_contrast_ratio(p.text_tertiary, bg);
        assert!(
            r_primary >= 7.0,
            "{name} 主文字在 {surf_name} 上对比度 {r_primary:.2}:1 过低"
        );
        assert!(
            r_secondary >= 4.5,
            "{name} 次文字在 {surf_name} 上对比度 {r_secondary:.2}:1 低于 WCAG AA"
        );
        assert!(
            r_tertiary >= 4.5,
            "{name} 辅助文字在 {surf_name} 上对比度 {r_tertiary:.2}:1 低于 WCAG AA"
        );
    }

    // 主胶囊、次胶囊、断开红字胶囊、蓝色链接与 Toast 均需满足 >= 4.5:1
    assert!(wcag_contrast_ratio(p.primary_pill_fg, p.primary_pill_bg) >= 4.5);
    assert!(wcag_contrast_ratio(p.secondary_pill_fg, p.secondary_pill_bg) >= 4.5);
    assert!(wcag_contrast_ratio(p.disconnect_fg, p.disconnect_bg) >= 4.5);
    assert!(wcag_contrast_ratio(p.disconnect_fg, p.disconnect_hover_bg) >= 4.5);
    assert!(wcag_contrast_ratio(p.link_blue, p.card_bg) >= 4.5);
    assert!(wcag_contrast_ratio(p.toast_ok_fg, p.toast_ok_bg) >= 5.5);
    assert!(wcag_contrast_ratio(p.toast_err_fg, p.toast_err_bg) >= 5.5);

    // 导航标题简洁，避免单行折行
    for page in NavPage::ALL {
        let title_zh = page.title_for_locale(UiLocale::ZhCn);
        let w = cjk_weighted_width(title_zh);
        assert!(w > 0.0 && w <= 8.0, "导航标题过长: {title_zh}");
        assert!(!page.title_for_locale(UiLocale::En).is_empty());
    }
}

#[test]
fn diagnostic_service_badges_stay_synchronized_across_all_service_lifecycle_states() {
    // 1) 启动中：统一展示 Info 态「正在启动后台…」，绝不展示绿色在线态
    assert!(!AgentServiceStatus::Starting.allows_mutations());
    assert_eq!(
        tracking_header_badge_for_service_locale(AgentServiceStatus::Starting, 120, UiLocale::ZhCn),
        (StatusTone::Info, "正在启动后台…".to_owned())
    );
    assert_eq!(
        openxr_runtime_badge_for_service_locale(
            AgentServiceStatus::Starting,
            true,
            false,
            UiLocale::ZhCn
        ),
        (StatusTone::Info, "正在启动后台…")
    );
    assert_eq!(
        hmd_link_badge_for_service_locale(AgentServiceStatus::Starting, true, UiLocale::ZhCn),
        (StatusTone::Info, "正在启动后台…")
    );
    assert_eq!(
        logs_subscription_badge_for_service_locale(
            AgentServiceStatus::Starting,
            DiagnosticLogLevel::Debug,
            UiLocale::ZhCn
        ),
        (StatusTone::Info, "正在启动后台…".to_owned())
    );

    // 2) 停止中：统一展示 Info 态「正在停止后台…」，且禁止写入操作
    assert!(!AgentServiceStatus::Stopping.allows_mutations());
    assert_eq!(
        tracking_header_badge_for_service_locale(AgentServiceStatus::Stopping, 120, UiLocale::ZhCn),
        (StatusTone::Info, "正在停止后台…".to_owned())
    );
    assert_eq!(
        openxr_runtime_badge_for_service_locale(
            AgentServiceStatus::Stopping,
            true,
            false,
            UiLocale::ZhCn
        ),
        (StatusTone::Info, "正在停止后台…")
    );
    assert_eq!(
        hmd_link_badge_for_service_locale(AgentServiceStatus::Stopping, true, UiLocale::ZhCn),
        (StatusTone::Info, "正在停止后台…")
    );
    assert_eq!(
        logs_subscription_badge_for_service_locale(
            AgentServiceStatus::Stopping,
            DiagnosticLogLevel::Warn,
            UiLocale::ZhCn
        ),
        (StatusTone::Info, "正在停止后台…".to_owned())
    );

    // 3) 主动停止后的预期离线：统一 Neutral 态「后台已停止」，绝不误报警告或绿色在线态
    assert!(!AgentServiceStatus::Stopped.allows_mutations());
    assert_eq!(
        tracking_header_badge_for_service_locale(AgentServiceStatus::Stopped, 120, UiLocale::ZhCn),
        (StatusTone::Neutral, "后台已停止".to_owned())
    );
    assert_eq!(
        openxr_runtime_badge_for_service_locale(
            AgentServiceStatus::Stopped,
            true,
            false,
            UiLocale::ZhCn
        ),
        (StatusTone::Neutral, "后台已停止 · 状态待同步")
    );
    assert_eq!(
        hmd_link_badge_for_service_locale(AgentServiceStatus::Stopped, true, UiLocale::ZhCn),
        (StatusTone::Neutral, "后台已停止")
    );
    assert_eq!(
        logs_subscription_badge_for_service_locale(
            AgentServiceStatus::Stopped,
            DiagnosticLogLevel::Warn,
            UiLocale::ZhCn
        ),
        (StatusTone::Neutral, "后台已停止 · 暂停订阅".to_owned())
    );

    // 4) 正常在线：允许写入并恢复各页真实业务徽标
    assert!(AgentServiceStatus::Online.allows_mutations());
    assert_eq!(
        tracking_header_badge_for_service_locale(AgentServiceStatus::Online, 120, UiLocale::ZhCn),
        (StatusTone::Success, "实时遥测中 · 累计 120 帧".to_owned())
    );
    assert_eq!(
        logs_subscription_badge_for_service_locale(
            AgentServiceStatus::Online,
            DiagnosticLogLevel::Warn,
            UiLocale::ZhCn
        ),
        (StatusTone::Neutral, "当前订阅级别：WARN".to_owned())
    );
}

#[test]
fn native_shell_dimensions_and_plan_b_nav_widths_match_windows_spec() {
    assert_eq!(SIDEBAR_WIDTH_PX, 272.0);
    assert_eq!(STANDARD_PAGE_MAX_W_PX, 622.0);
    assert_eq!(CONNECTED_PANEL_MAX_W_PX, 654.0);

    // 方案 B：3 个原生导航 + 1 个系统与诊断扩展导航 = 4 项
    assert_eq!(NavPage::PRIMARY_NATIVE.len(), 3);
    assert_eq!(NavPage::LINUX_EXTENSIONS.len(), 1);
    assert_eq!(NavPage::ALL.len(), 4);

    assert_eq!(page_max_width_px(NavPage::Device), CONNECTED_PANEL_MAX_W_PX);
    assert_eq!(page_max_width_px(NavPage::Settings), STANDARD_PAGE_MAX_W_PX);
    assert_eq!(page_max_width_px(NavPage::Support), STANDARD_PAGE_MAX_W_PX);
    assert_eq!(
        page_max_width_px(NavPage::SystemDiag),
        STANDARD_PAGE_MAX_W_PX
    );
}

fn srgb_distance(a: Hsla, b: Hsla) -> f64 {
    let ar = a.to_rgb();
    let br = b.to_rgb();
    let dr = f64::from(ar.r - br.r);
    let dg = f64::from(ar.g - br.g);
    let db = f64::from(ar.b - br.b);
    (dr * dr + dg * dg + db * db).sqrt()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn native_buttons_render_opaque_idle_colors_with_high_contrast_and_zero_button_custom_variant() {
    let mode_name = "light";
    let palette = NativePalette::light();
    {
        for kind in NativeButtonKind::ALL {
            let btn = NativeButton::new("test-btn", kind, palette);
            let c = btn.colors();
            assert_eq!(c, palette.button_colors(kind));

            // 1) 静止态 / 悬停态 / 按下态填充色与前景/边框全部为 100% 不透明实色（绝非 0.2 半透明）
            for (state_name, color) in [
                ("idle_bg", c.idle_bg),
                ("idle_fg", c.idle_fg),
                ("idle_border", c.idle_border),
                ("hover_bg", c.hover_bg),
                ("hover_fg", c.hover_fg),
                ("hover_border", c.hover_border),
                ("active_bg", c.active_bg),
                ("active_fg", c.active_fg),
                ("active_border", c.active_border),
                ("disabled_bg", c.disabled_bg),
                ("disabled_fg", c.disabled_fg),
            ] {
                assert!(
                    color.a >= 0.99,
                    "{mode_name} {kind:?} {state_name} must be opaque (alpha >= 0.99), got alpha={}",
                    color.a
                );
            }

            // 2) 静止态、悬停态、按下态前景色与实色背景均满足 WCAG AA (>= 4.5:1) 高对比度
            let idle_ratio = wcag_contrast_ratio(c.idle_fg, c.idle_bg);
            let hover_ratio = wcag_contrast_ratio(c.hover_fg, c.hover_bg);
            let active_ratio = wcag_contrast_ratio(c.active_fg, c.active_bg);
            assert!(
                idle_ratio >= 4.5 && hover_ratio >= 4.5 && active_ratio >= 4.5,
                "{mode_name} {kind:?} contrast too low: idle={idle_ratio:.2}:1 hover={hover_ratio:.2}:1 active={active_ratio:.2}:1"
            );

            // 3) 静止态按钮背景与弹窗/卡片底色之间存在显著色差，绝不与白卡/主底融为一体
            let dist_card = srgb_distance(c.idle_bg, palette.card_bg);
            let dist_main = srgb_distance(c.idle_bg, palette.main_bg);
            let dist_border_card = srgb_distance(c.idle_border, palette.card_bg);
            assert!(
                dist_card >= 0.08,
                "{mode_name} {kind:?} idle_bg blends into card_bg (sRGB dist={dist_card:.4})"
            );
            assert!(
                dist_main >= 0.05,
                "{mode_name} {kind:?} idle_bg blends into main_bg (sRGB dist={dist_main:.4})"
            );
            assert!(
                dist_border_card >= 0.14,
                "{mode_name} {kind:?} idle_border too faint on card_bg (sRGB dist={dist_border_card:.4})"
            );

            // 4) 静止态、悬停态、按下态具备清晰状态反馈差异
            assert_ne!(
                c.idle_bg, c.hover_bg,
                "{mode_name} {kind:?} hover_bg must differ from idle_bg"
            );
            assert_ne!(
                c.hover_bg, c.active_bg,
                "{mode_name} {kind:?} active_bg must differ from hover_bg"
            );

            // 5) 禁用态检查：主按钮倒计时禁用态仍满足 WCAG AA (>= 4.5:1) 可读性；次按钮/断开按钮清晰弱化
            match kind {
                NativeButtonKind::Primary => {
                    assert!((c.disabled_opacity - 1.0).abs() < 1e-6);
                    let disabled_ratio = wcag_contrast_ratio(c.disabled_fg, c.disabled_bg);
                    assert!(
                        disabled_ratio >= 4.5,
                        "{mode_name} Primary disabled text contrast too low: {disabled_ratio:.2}:1"
                    );
                    assert_ne!(c.disabled_bg, c.idle_bg);
                    assert!(
                        srgb_distance(c.disabled_bg, palette.modal_surface) >= 0.15,
                        "{mode_name} Primary disabled_bg too close to modal_surface"
                    );
                }
                NativeButtonKind::Secondary | NativeButtonKind::Disconnect => {
                    assert!(
                        (0.35..=0.45).contains(&c.disabled_opacity),
                        "{mode_name} {kind:?} disabled_opacity should be 0.35..=0.45, got {}",
                        c.disabled_opacity
                    );
                }
            }
        }
    }

    // 6) 明确校验浅色主题下主按钮静止态就是原生深炭黑 #282828 + 纯白文字 #FFFFFF
    let light_primary = NativePalette::light().button_colors(NativeButtonKind::Primary);
    assert_eq!(light_primary.idle_bg, srgb_hex(0x282828));
    assert_eq!(light_primary.idle_fg, srgb_hex(0xFFFFFF));

    // 7) 源码防回退检查：crates/pico-gui/src 不得再调用会将静止态乘 20% 透明度的 ButtonCustomVariant::new
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut rs_files = Vec::new();
    collect_rs_files(&src_dir, &mut rs_files);
    assert!(!rs_files.is_empty());
    for file in rs_files {
        let content = fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        for (line_idx, line) in lines.iter().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            assert!(
                !code.contains("ButtonCustomVariant::new") && !code.contains(".custom("),
                "found forbidden 20%-alpha ButtonCustomVariant usage in {}:{}: {}",
                file.display(),
                line_idx + 1,
                line.trim()
            );

            // 防外层重复叠加禁用 opacity：NativeButton / native_*_button 前 3 行父容器不得再包 `.opacity(`
            let is_native_btn_call = code.contains("native_primary_button(")
                || code.contains("native_secondary_button(")
                || code.contains("native_disconnect_button(")
                || code.contains("NativeButton::new(");
            if is_native_btn_call {
                let start = line_idx.saturating_sub(3);
                for (prev_idx, prev_line) in lines[start..line_idx].iter().enumerate() {
                    let prev_code = prev_line.split("//").next().unwrap_or("");
                    assert!(
                        !prev_code.contains(".opacity("),
                        "found duplicate outer .opacity() wrapping NativeButton in {}:{} (button at line {})",
                        file.display(),
                        start + prev_idx + 1,
                        line_idx + 1
                    );
                }
            }
        }
    }
}

#[test]
fn native_button_visual_state_resolution_single_layer_disabled_contrast_and_fg_inheritance() {
    let mode_name = "light";
    let palette = NativePalette::light();
    {
        for kind in NativeButtonKind::ALL {
            let c = palette.button_colors(kind);

            // 1) 单层禁用态实际合成对比度校验（避免 0.3 * 0.4 = 0.12 叠乘塌陷到 1.31:1）
            let disabled_vis = c.resolve_visual_state(true, false, false);
            assert!(!disabled_vis.interactive);
            assert_eq!(disabled_vis.base_bg, c.disabled_bg);
            assert_eq!(disabled_vis.base_fg, c.disabled_fg);
            assert_eq!(disabled_vis.base_border, c.disabled_border);
            assert_eq!(disabled_vis.hover_override, None);
            assert_eq!(disabled_vis.active_override, None);

            let eff_alpha = disabled_vis.opacity.unwrap_or(1.0);
            for (surface_name, surface_bg) in [
                ("main_bg", palette.main_bg),
                ("card_bg", palette.card_bg),
                ("modal_surface", palette.modal_surface),
            ] {
                let mut bg_rgba = disabled_vis.base_bg.to_rgb();
                bg_rgba.a = eff_alpha;
                let composited_bg = composite_over(bg_rgba, surface_bg.to_rgb());
                let mut fg_rgba = disabled_vis.base_fg.to_rgb();
                fg_rgba.a = eff_alpha;
                let composited_fg = composite_over(fg_rgba, composited_bg);
                let ratio = wcag_contrast_ratio(composited_fg.into(), composited_bg.into());
                let min_ratio = match kind {
                    NativeButtonKind::Primary => 4.5,
                    NativeButtonKind::Secondary => 2.2,
                    NativeButtonKind::Disconnect => 1.8,
                };
                assert!(
                    ratio >= min_ratio,
                    "{mode_name} {kind:?} single-layer disabled contrast on {surface_name} is {ratio:.2}:1 (< {min_ratio}:1)"
                );
            }

            // 2) 正常静止态：可交互，悬停覆写为 hover_*，按下覆写为 active_*，无整体降透
            let idle_vis = c.resolve_visual_state(false, false, false);
            assert!(idle_vis.interactive);
            assert_eq!(idle_vis.base_bg, c.idle_bg);
            assert_eq!(idle_vis.base_fg, c.idle_fg);
            assert_eq!(idle_vis.base_border, c.idle_border);
            assert_eq!(
                idle_vis.hover_override,
                Some((c.hover_bg, c.hover_fg, c.hover_border))
            );
            assert_eq!(
                idle_vis.active_override,
                Some((c.active_bg, c.active_fg, c.active_border))
            );
            assert_eq!(idle_vis.opacity, None);

            // 3) open / selected 态（如下拉触发器展开）：基础固定为 active_*，且 hover_override 为 None 不覆盖展开底色
            let open_vis = c.resolve_visual_state(false, false, true);
            assert!(open_vis.interactive);
            assert_eq!(open_vis.base_bg, c.active_bg);
            assert_eq!(open_vis.base_fg, c.active_fg);
            assert_eq!(open_vis.base_border, c.active_border);
            assert_eq!(open_vis.hover_override, None);
            assert_eq!(
                open_vis.active_override,
                Some((c.active_bg, c.active_fg, c.active_border))
            );
            assert_eq!(open_vis.opacity, None);

            // 4) loading 态：不可交互，无悬停/按下覆盖，柔和降透 0.85
            let loading_vis = c.resolve_visual_state(false, true, false);
            assert!(!loading_vis.interactive);
            assert_eq!(loading_vis.base_bg, c.idle_bg);
            assert_eq!(loading_vis.base_fg, c.idle_fg);
            assert_eq!(loading_vis.hover_override, None);
            assert_eq!(loading_vis.active_override, None);
            assert_eq!(loading_vis.opacity, Some(0.85));
        }
    }

    // 5) Disconnect 按钮在浅色模式下悬停/按下前景色与静止态明显区分，依赖标签继承外层 text_color 生效
    {
        let palette = NativePalette::light();
        let dc = palette.button_colors(NativeButtonKind::Disconnect);
        assert_ne!(dc.hover_fg, dc.idle_fg);
        assert_ne!(dc.active_fg, dc.hover_fg);
    }

    // 6) 源码护栏：确认 NativeButton::render 内层 label/icon 不再写死 `.text_color(` 遮蔽 hover_fg/active_fg，
    //    且外层始终无条件注册 `.hover(`
    let theme_src = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui/theme/native_button.rs"),
    )
    .unwrap();
    let render_block = theme_src
        .split("impl RenderOnce for NativeButton")
        .nth(1)
        .and_then(|s| s.split("pub fn native_primary_button").next())
        .expect("NativeButton RenderOnce impl must exist");
    let icon_and_label_section = render_block
        .split(".when(!self.loading,")
        .nth(1)
        .and_then(|s| s.split(".children(self.children)").next())
        .expect("NativeButton icon/label branches must exist");
    let icon_and_label_code: String = icon_and_label_section
        .lines()
        .map(|line| line.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !icon_and_label_code.contains(".text_color("),
        "inner icon/label in NativeButton::render must inherit outer text_color rather than hardcoding .text_color(): {icon_and_label_code}"
    );
    assert!(
        render_block.contains("\n            .hover(move |s|"),
        "NativeButton::render must register .hover(...) unconditionally at top level of h_flex()"
    );
}

#[test]
fn desktop_perf_wifi_and_fps_telemetry_formatting_supports_zh_en_and_fallback() {
    use pico_gui::i18n::format_stream_fps_summary;
    use pico_gui::state::{format_desktop_display_fps, format_desktop_perf_link_telemetry};
    use pico_ipc::control::{DesktopDisplayStreamStatView, StreamingTelemetryView, UiLocale};

    // 1) 未收到头显上报（或有线无无线字段）时保持清晰 N/A 空态
    let empty = StreamingTelemetryView::default();
    let empty_disp = format_desktop_perf_link_telemetry(&empty, UiLocale::ZhCn);
    assert_eq!(empty_disp.wired_bandwidth, "N/A");
    assert_eq!(empty_disp.wifi_band, "N/A");
    assert_eq!(empty_disp.wifi_bandwidth, "N/A");
    assert_eq!(empty_disp.network_strength, "N/A");

    // 2) 注入头显上报的 Wi-Fi 遥测后真实呈现频段+信道、无线连接速率与中英信号强度
    let live = StreamingTelemetryView {
        wifi_band: Some("5 GHz".to_owned()),
        wifi_channel: Some("149".to_owned()),
        wifi_link_speed: Some("1201 Mbps".to_owned()),
        wifi_rssi_dbm: Some(-48),
        wired_bandwidth: Some("USB 3.2 · 5 Gbps".to_owned()),
        ..StreamingTelemetryView::default()
    };

    let zh = format_desktop_perf_link_telemetry(&live, UiLocale::ZhCn);
    assert_eq!(zh.wifi_band, "5 GHz (Ch 149)");
    assert_eq!(zh.wifi_bandwidth, "1201 Mbps");
    assert_eq!(zh.network_strength, "-48 dBm · 极佳");
    assert_eq!(zh.wired_bandwidth, "USB 3.2 · 5 Gbps");

    let en = format_desktop_perf_link_telemetry(&live, UiLocale::En);
    assert_eq!(en.wifi_band, "5 GHz (Ch 149)");
    assert_eq!(en.wifi_bandwidth, "1201 Mbps");
    assert_eq!(en.network_strength, "-48 dBm · Excellent");

    // 3) 停帧后 push_fps=0.0 仍清晰保留协商目标帧率与头显上报实际帧率（中英全覆盖）
    let disp_zero = DesktopDisplayStreamStatView {
        display_name: "DP-2".to_owned(),
        width: 3840,
        height: 2160,
        fps: 0,
        target_fps: 60,
    };
    assert_eq!(format_desktop_display_fps(&disp_zero), "0 / 60 fps");
    let disp_full = DesktopDisplayStreamStatView {
        fps: 60,
        ..disp_zero
    };
    assert_eq!(format_desktop_display_fps(&disp_full), "60 fps");

    assert_eq!(
        format_stream_fps_summary(UiLocale::ZhCn, 0.0, 60, 59, "0 Kbps"),
        "0.0 / 60 fps · 头显 59 fps · 0 Kbps"
    );
    assert_eq!(
        format_stream_fps_summary(UiLocale::En, 59.8, 60, 60, "45.2 Mbps"),
        "59.8 / 60 fps · HMD 60 fps · 45.2 Mbps"
    );
}
