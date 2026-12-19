use gpui_kit::component::v_flex;
use gpui_kit::*;
use pico_ipc::control::UiLocale;

use super::{
    modal_body_text, modal_dual_buttons, modal_pill_danger, modal_pill_secondary,
    modal_risk_list_box, render_confirm_modal_template, render_text_dual_confirm_modal,
};
use crate::i18n::{self, TextKey, tr};
use crate::state::{NavPage, StopAgentRiskInfo};
use crate::ui::ControlPanelView;
use crate::ui::theme::{NativePalette, native_primary_button};

pub(super) fn render_high_quality_confirm_modal(
    preset: pico_ipc::control::VrResolutionPreset,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    render_text_dual_confirm_modal(
        "high-quality-confirm-dialog",
        tr(locale, TextKey::ModalHighQualityTitle),
        i18n::format_high_quality_body(locale, preset),
        "btn-hq-cancel",
        tr(locale, TextKey::BtnCancel),
        |view, _, _, cx| view.dismiss_modal(cx),
        "btn-hq-confirm",
        tr(locale, TextKey::BtnConfirm),
        move |view, _, window, cx| view.confirm_high_quality_resolution(preset, window, cx),
        p,
        cx,
    )
}

pub(super) fn render_high_bitrate_warning_modal(
    mbps: u16,
    rec: u16,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    render_confirm_modal_template(
        "high-bitrate-warning-dialog",
        tr(locale, TextKey::ModalHighBitrateTitle),
        modal_body_text(i18n::format_high_bitrate_body(locale, mbps, rec), p),
        native_primary_button("btn-high-bitrate-ok", p)
            .w_full()
            .h(px(48.))
            .rounded_full()
            .label(tr(locale, TextKey::BtnGotIt))
            .on_click(cx.listener(|view, _, _, cx| view.dismiss_modal(cx)))
            .into_any_element(),
        p,
    )
}

pub(super) fn render_ultra_bitrate_warning_modal(
    mbps: u16,
    secs: u8,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    render_confirm_modal_template(
        "ultra-bitrate-warning-dialog",
        tr(locale, TextKey::ModalUltraBitrateTitle),
        modal_body_text(i18n::format_ultra_bitrate_body(locale, mbps), p),
        native_primary_button("btn-ultra-bitrate-ok", p)
            .w_full()
            .h(px(48.))
            .rounded_full()
            .label(i18n::format_got_it_countdown(locale, secs))
            .disabled(secs > 0)
            .on_click(cx.listener(|view, _, _, cx| {
                if view.active_modal.can_confirm_ultra_bitrate() {
                    view.dismiss_modal(cx);
                }
            }))
            .into_any_element(),
        p,
    )
}

pub(super) fn render_developer_mode_confirm_modal(
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    render_text_dual_confirm_modal(
        "developer-mode-confirm-dialog",
        tr(locale, TextKey::ModalDevModeTitle),
        tr(locale, TextKey::ModalDevModeBody),
        "btn-dev-mode-cancel",
        tr(locale, TextKey::BtnCancel),
        |view, _, _, cx| view.dismiss_modal(cx),
        "btn-dev-mode-confirm",
        tr(locale, TextKey::BtnEnable),
        |view, _, _, cx| view.confirm_enable_developer_mode(cx),
        p,
        cx,
    )
}

pub(super) fn render_openxr_switch_failed_modal(
    detail: &str,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    render_text_dual_confirm_modal(
        "openxr-switch-failed-dialog",
        tr(locale, TextKey::ModalOpenXrFailedTitle),
        i18n::format_openxr_failed_body(locale, detail),
        "btn-oxr-fail-help",
        tr(locale, TextKey::BtnHelpCenter),
        |view, _, _, cx| {
            view.dismiss_modal(cx);
            view.switch_page(NavPage::Support, cx);
        },
        "btn-oxr-fail-ok",
        tr(locale, TextKey::BtnGotIt),
        |view, _, _, cx| view.dismiss_modal(cx),
        p,
        cx,
    )
}

pub(super) fn render_reset_game_settings_confirm_modal(
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    render_text_dual_confirm_modal(
        "reset-game-settings-dialog",
        tr(locale, TextKey::ModalResetGameTitle),
        tr(locale, TextKey::ModalResetGameBody),
        "btn-reset-game-cancel",
        tr(locale, TextKey::BtnDiscard),
        |view, _, _, cx| view.dismiss_modal(cx),
        "btn-reset-game-confirm",
        tr(locale, TextKey::BtnReset),
        |view, _, window, cx| view.confirm_reset_game_settings(window, cx),
        p,
        cx,
    )
}

pub(super) fn render_reset_audio_settings_confirm_modal(
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    render_text_dual_confirm_modal(
        "reset-audio-settings-dialog",
        tr(locale, TextKey::ModalResetAudioTitle),
        tr(locale, TextKey::ModalResetAudioBody),
        "btn-reset-audio-cancel",
        tr(locale, TextKey::BtnDiscard),
        |view, _, _, cx| view.dismiss_modal(cx),
        "btn-reset-audio-confirm",
        tr(locale, TextKey::BtnReset),
        |view, _, window, cx| view.confirm_reset_audio_settings(window, cx),
        p,
        cx,
    )
}

pub(super) fn render_close_tray_ask_modal(
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    render_text_dual_confirm_modal(
        "close-tray-ask-dialog",
        tr(locale, TextKey::ModalCloseTrayTitle),
        tr(locale, TextKey::ModalCloseTrayBody),
        "btn-close-quit-direct",
        tr(locale, TextKey::BtnQuitDirectly),
        |view, _, window, cx| view.choose_close_tray_policy(false, window, cx),
        "btn-close-minimize-tray",
        tr(locale, TextKey::BtnMinimizeToTray),
        |view, _, window, cx| view.choose_close_tray_policy(true, window, cx),
        p,
        cx,
    )
}

pub(super) fn render_streaming_quit_confirm_modal(
    risk: &StopAgentRiskInfo,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    render_confirm_modal_template(
        "streaming-quit-confirm-dialog",
        tr(locale, TextKey::ModalStreamingQuitTitle),
        modal_risk_list_box(risk.risk_lines_for_locale(locale), p).into_any_element(),
        modal_dual_buttons(
            modal_pill_secondary(
                "btn-quit-streaming-cancel",
                tr(locale, TextKey::BtnCancel),
                p,
            )
            .on_click(cx.listener(|view, _, _, cx| view.dismiss_modal(cx))),
            modal_pill_danger(
                "btn-quit-streaming-confirm",
                tr(locale, TextKey::BtnQuit),
                p,
            )
            .on_click(cx.listener(|view, _, window, cx| {
                view.confirm_shutdown_and_quit(window, cx);
            })),
        ),
        p,
    )
}

/// 停止后台服务前的防误点安全确认弹窗（统一 480px 16px 圆角风格）。
pub fn render_stop_agent_confirm_modal(
    risk: &StopAgentRiskInfo,
    stopping: bool,
    locale: UiLocale,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    let p = NativePalette::current();
    let body = v_flex()
        .w_full()
        .gap_4()
        .child(modal_risk_list_box(risk.risk_lines_for_locale(locale), p))
        .child(
            div()
                .text_xs()
                .text_color(p.text_tertiary)
                .child(tr(locale, TextKey::ModalStopAgentBody)),
        )
        .into_any_element();
    render_confirm_modal_template(
        "stop-agent-confirm-dialog",
        tr(locale, TextKey::ModalStopAgentTitle),
        body,
        modal_dual_buttons(
            modal_pill_secondary("btn-stop-agent-cancel", tr(locale, TextKey::BtnCancel), p)
                .disabled(stopping)
                .on_click(cx.listener(|view, _, _, cx| view.cancel_stop_agent_confirm(cx))),
            modal_pill_danger(
                "btn-stop-agent-confirm",
                if stopping {
                    tr(locale, TextKey::BtnStopping)
                } else {
                    tr(locale, TextKey::BtnConfirmStop)
                },
                p,
            )
            .loading(stopping)
            .disabled(stopping)
            .on_click(cx.listener(|view, _, _, cx| view.confirm_stop_agent(cx))),
        ),
        p,
    )
}
