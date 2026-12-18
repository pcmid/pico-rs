use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use pico_ipc::control::{UiLocale, friendly_headset_name};

use crate::i18n::{self, TextKey, tr};
use crate::state::{
    LocalIpv4Interface, NavPage, StopAgentRiskInfo, UiModalState, WirelessConfirmModalView,
    discovered_headset_display_title_for_locale, is_discovered_headset_connected,
};
use crate::ui::ControlPanelView;
use crate::ui::theme::{
    NativePalette, StatusTone, native_disconnect_button, native_primary_button,
    native_secondary_button, status_notice, status_pill, tabular_nums_features,
};
use crate::ui::vst_color_picker::render_vst_color_picker_modal;

/// 原生 480px 宽、`16px` 圆角弹窗外壳（高度封顶 `520px`，确保 `600px` 基准窗口下上下圆角完整不被裁切）。
fn native_modal_shell(id: &'static str, p: NativePalette, content: impl IntoElement) -> AnyElement {
    div()
        .id((id, 0u32))
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(p.modal_backdrop)
        .p_6()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            v_flex()
                .id(id)
                .w(px(480.))
                .max_w_full()
                .max_h(px(520.))
                .overflow_hidden()
                .gap_5()
                .p_6()
                .rounded(px(16.))
                .bg(p.modal_surface)
                .border_1()
                .border_color(p.card_border)
                .shadow_lg()
                .child(content),
        )
        .into_any_element()
}

/// 顶层 30 秒无线连接确认弹窗（直接由 `DaemonStateView` 与单调时钟派生，最高优先级）。
pub fn render_wireless_confirm_modal(
    modal: &WirelessConfirmModalView,
    in_flight: bool,
    last_error: Option<&str>,
    locale: UiLocale,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let p = NativePalette::current();
    let progress_ratio = (f32::from(modal.progress_pct) / 100.0).clamp(0.0, 1.0);
    let countdown_tone = if modal.remaining_secs <= 8 {
        StatusTone::Danger
    } else {
        StatusTone::Warning
    };
    let bar_color = if modal.remaining_secs <= 8 {
        p.battery_low
    } else {
        p.switch_blue
    };
    let friendly_name = friendly_headset_name(&modal.hmd_name);
    let accept_cmd = modal.accept_command();
    let reject_cmd = modal.reject_command();

    native_modal_shell(
        "wireless-confirm-dialog",
        p,
        v_flex()
            .w_full()
            .gap_4()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text_primary)
                            .child(tr(locale, TextKey::ModalConnectRequestTitle)),
                    )
                    .child(status_pill(
                        i18n::format_remaining_secs(locale, modal.remaining_secs),
                        countdown_tone,
                        cx,
                    )),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(p.text_secondary)
                    .child(i18n::format_wireless_connect_body(locale, &friendly_name)),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap_2()
                    .p_3p5()
                    .rounded(px(10.))
                    .bg(p.main_bg)
                    .border_1()
                    .border_color(p.card_border)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_secondary)
                                    .child(tr(locale, TextKey::LabelHeadsetDevice)),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child(friendly_name),
                            ),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_secondary)
                                    .child(tr(locale, TextKey::LabelSourceIp)),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_features(tabular_nums_features())
                                    .text_color(p.text_primary)
                                    .child(modal.peer_ip.clone()),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h(px(6.))
                    .rounded_full()
                    .bg(p.battery_empty)
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(relative(progress_ratio))
                            .rounded_full()
                            .bg(bar_color),
                    ),
            )
            .when_some(last_error, |this, err| {
                this.child(status_notice(
                    StatusTone::Danger,
                    i18n::format_submit_failed(locale, err),
                    true,
                    cx,
                ))
            })
            .child(modal_dual_buttons(
                modal_pill_secondary(
                    "btn-wireless-reject",
                    if in_flight {
                        tr(locale, TextKey::BtnProcessing)
                    } else {
                        tr(locale, TextKey::BtnReject)
                    },
                    p,
                )
                .disabled(in_flight)
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.submit_wireless_decision(reject_cmd.clone(), false, cx);
                })),
                modal_pill_primary(
                    "btn-wireless-accept",
                    if in_flight {
                        tr(locale, TextKey::BtnConfirming)
                    } else {
                        tr(locale, TextKey::BtnAcceptConnect)
                    },
                    p,
                )
                .loading(in_flight)
                .disabled(in_flight)
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.submit_wireless_decision(accept_cmd.clone(), true, cx);
                })),
            )),
    )
}

/// 渲染统一模态弹窗状态机中的当前弹窗。
pub fn render_active_ui_modal(
    view: &ControlPanelView,
    cx: &mut Context<ControlPanelView>,
) -> Option<AnyElement> {
    let p = NativePalette::current();
    let locale = view.current_locale();
    match &view.active_modal {
        UiModalState::None => None,
        UiModalState::CloseTrayAsk => Some(render_close_tray_ask_modal(locale, p, cx)),
        UiModalState::StreamingQuitConfirm(risk) => {
            Some(render_streaming_quit_confirm_modal(risk, locale, p, cx))
        }
        UiModalState::StopAgentConfirm(risk) => Some(render_stop_agent_confirm_modal(
            risk,
            view.agent_control.is_stopping(),
            locale,
            cx,
        )),
        UiModalState::LocalIpList => Some(render_local_ip_list_modal(
            &view.local_interfaces,
            view.snapshot.state.manual_detect_endpoint.as_deref(),
            locale,
            p,
            cx,
        )),
        UiModalState::ManualPeerConnect => {
            Some(render_manual_peer_connect_modal(view, locale, p, cx))
        }
        UiModalState::HighQualityConfirm { target } => {
            Some(render_high_quality_confirm_modal(*target, locale, p, cx))
        }
        UiModalState::HighBitrateWarning {
            bitrate_mbps,
            recommended_mbps,
        } => Some(render_high_bitrate_warning_modal(
            *bitrate_mbps,
            *recommended_mbps,
            locale,
            p,
            cx,
        )),
        UiModalState::UltraBitrateWarning {
            bitrate_mbps,
            countdown_remaining_secs,
        } => Some(render_ultra_bitrate_warning_modal(
            *bitrate_mbps,
            *countdown_remaining_secs,
            locale,
            p,
            cx,
        )),
        UiModalState::DeveloperModeConfirm => {
            Some(render_developer_mode_confirm_modal(locale, p, cx))
        }
        UiModalState::OpenXrSwitchFailed { detail } => {
            Some(render_openxr_switch_failed_modal(detail, locale, p, cx))
        }
        UiModalState::ResetGameSettingsConfirm => {
            Some(render_reset_game_settings_confirm_modal(locale, p, cx))
        }
        UiModalState::ResetAudioSettingsConfirm => {
            Some(render_reset_audio_settings_confirm_modal(locale, p, cx))
        }
        UiModalState::VstColorPicker(session) => {
            Some(render_vst_color_picker_modal(view, session, cx).into_any_element())
        }
    }
}

/// 统一确认弹窗模板（标题 + 正文/自定义中间内容 + 48px 全圆角单/双按钮栏）。
fn render_confirm_modal_template(
    dialog_id: &'static str,
    title: impl Into<SharedString>,
    body: AnyElement,
    actions: AnyElement,
    p: NativePalette,
) -> AnyElement {
    native_modal_shell(
        dialog_id,
        p,
        v_flex()
            .w_full()
            .gap_4()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text_primary)
                    .child(title.into()),
            )
            .child(body)
            .child(actions),
    )
}

fn modal_body_text(text: impl Into<SharedString>, p: NativePalette) -> AnyElement {
    div()
        .text_sm()
        .text_color(p.text_secondary)
        .child(text.into())
        .into_any_element()
}

fn modal_risk_list_box(lines: Vec<String>, p: NativePalette) -> Div {
    v_flex()
        .w_full()
        .gap_1p5()
        .p_3p5()
        .rounded(px(10.))
        .bg(p.main_bg)
        .border_1()
        .border_color(p.card_border)
        .children(
            lines
                .into_iter()
                .map(|line| div().text_xs().text_color(p.text_secondary).child(line)),
        )
}

fn modal_dual_buttons(left: impl IntoElement, right: impl IntoElement) -> AnyElement {
    h_flex()
        .w_full()
        .gap_3()
        .child(left)
        .child(right)
        .into_any_element()
}

fn modal_pill_secondary(
    id: &'static str,
    label: impl Into<SharedString>,
    p: NativePalette,
) -> crate::ui::theme::NativeButton {
    native_secondary_button(id, p)
        .flex_1()
        .h(px(48.))
        .rounded_full()
        .label(label.into())
}

fn modal_pill_primary(
    id: &'static str,
    label: impl Into<SharedString>,
    p: NativePalette,
) -> crate::ui::theme::NativeButton {
    native_primary_button(id, p)
        .flex_1()
        .h(px(48.))
        .rounded_full()
        .label(label.into())
}

fn modal_pill_danger(
    id: &'static str,
    label: impl Into<SharedString>,
    p: NativePalette,
) -> crate::ui::theme::NativeButton {
    native_disconnect_button(id, p)
        .flex_1()
        .h(px(48.))
        .rounded_full()
        .label(label.into())
}

#[allow(clippy::too_many_arguments)]
fn render_text_dual_confirm_modal(
    dialog_id: &'static str,
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    cancel_id: &'static str,
    cancel_label: impl Into<SharedString>,
    on_cancel: impl Fn(&mut ControlPanelView, &ClickEvent, &mut Window, &mut Context<ControlPanelView>)
    + 'static,
    confirm_id: &'static str,
    confirm_label: impl Into<SharedString>,
    on_confirm: impl Fn(&mut ControlPanelView, &ClickEvent, &mut Window, &mut Context<ControlPanelView>)
    + 'static,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    render_confirm_modal_template(
        dialog_id,
        title,
        modal_body_text(body, p),
        modal_dual_buttons(
            modal_pill_secondary(cancel_id, cancel_label, p).on_click(cx.listener(on_cancel)),
            modal_pill_primary(confirm_id, confirm_label, p).on_click(cx.listener(on_confirm)),
        ),
        p,
    )
}

fn render_high_quality_confirm_modal(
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

fn render_high_bitrate_warning_modal(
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

fn render_ultra_bitrate_warning_modal(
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

fn render_developer_mode_confirm_modal(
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

fn render_openxr_switch_failed_modal(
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

fn render_reset_game_settings_confirm_modal(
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

fn render_reset_audio_settings_confirm_modal(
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

fn render_close_tray_ask_modal(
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

fn render_streaming_quit_confirm_modal(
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

fn render_local_ip_list_modal(
    interfaces: &[LocalIpv4Interface],
    endpoint: Option<&str>,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    let port_suffix = endpoint
        .and_then(|ep| ep.split_once(':'))
        .map(|(_, port)| format!(":{port}"))
        .unwrap_or_default();

    native_modal_shell(
        "local-ip-list-dialog",
        p,
        v_flex()
            .w_full()
            .min_h_0()
            .gap_4()
            .child(
                div()
                    .flex_shrink_0()
                    .text_lg()
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text_primary)
                    .child(tr(locale, TextKey::ModalViewIpTitle)),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(tr(locale, TextKey::ModalViewIpBody)),
            )
            .child(
                v_flex()
                    .id("local-ip-list-scroll")
                    .w_full()
                    .max_h(px(260.))
                    .gap_2()
                    .overflow_y_scrollbar()
                    .when(interfaces.is_empty(), |this| {
                        this.child(
                            div()
                                .flex_shrink_0()
                                .p_3()
                                .rounded(px(8.))
                                .bg(p.main_bg)
                                .text_xs()
                                .text_color(p.text_secondary)
                                .child(
                                    endpoint
                                        .map(|ep| i18n::format_current_direct_endpoint(locale, ep))
                                        .unwrap_or_else(|| {
                                            tr(locale, TextKey::NoLocalIpv4Detected).to_owned()
                                        }),
                                ),
                        )
                    })
                    .children(interfaces.iter().map(|iface| {
                        let kind = i18n::format_nic_kind(locale, iface.is_wireless);
                        let addr_display = format!("{}{}", iface.ipv4, port_suffix);
                        h_flex()
                            .w_full()
                            .flex_shrink_0()
                            .items_center()
                            .justify_between()
                            .px_3p5()
                            .py_2p5()
                            .rounded(px(8.))
                            .bg(p.main_bg)
                            .border_1()
                            .border_color(p.card_border)
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child(iface.iface_name.clone()),
                                    )
                                    .child(div().text_xs().text_color(p.text_tertiary).child(kind)),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .font_features(tabular_nums_features())
                                    .text_color(p.text_primary)
                                    .child(addr_display),
                            )
                    })),
            )
            .child(
                div().flex_shrink_0().w_full().child(
                    native_primary_button("btn-local-ip-close", p)
                        .w_full()
                        .h(px(44.))
                        .rounded_full()
                        .label(tr(locale, TextKey::BtnGotIt))
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.dismiss_modal(cx);
                        })),
                ),
            ),
    )
}

fn render_manual_peer_connect_modal(
    view: &ControlPanelView,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    let online = view.service_status().allows_mutations();
    let discovered = &view.snapshot.state.discovered_headsets;
    let conn_state = &view.snapshot.state.connection_state;

    native_modal_shell(
        "manual-peer-connect-dialog",
        p,
        v_flex()
            .w_full()
            .min_h_0()
            .gap_4()
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text_primary)
                            .child(tr(locale, TextKey::ModalManualPeerTitle)),
                    )
                    .child(
                        native_secondary_button("btn-manual-modal-close", p)
                            .xsmall()
                            .rounded_full()
                            .tooltip(tr(locale, TextKey::TooltipClose))
                            .icon(Icon::new(IconName::Close).with_size(Size::XSmall))
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.dismiss_modal(cx);
                            })),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .flex_shrink_0()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_secondary)
                            .child(tr(locale, TextKey::ModalManualPeerBody)),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&view.manual_ip_input)
                                        .disabled(!online || view.manual_connect.in_flight)
                                        .cleanable(true),
                                ),
                            )
                            .child(
                                native_primary_button("btn-manual-ip-probe", p)
                                    .h(px(36.))
                                    .rounded_full()
                                    .label(if view.manual_connect.in_flight {
                                        tr(locale, TextKey::BtnProbing)
                                    } else {
                                        tr(locale, TextKey::BtnConnect)
                                    })
                                    .loading(view.manual_connect.in_flight)
                                    .disabled(!online || view.manual_connect.in_flight)
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.submit_manual_ip_probe(cx);
                                    })),
                            ),
                    )
                    .when_some(
                        view.manual_connect.validation_error.as_ref(),
                        |this, err| {
                            this.child(status_notice(StatusTone::Danger, err.clone(), true, cx))
                        },
                    )
                    .when_some(view.manual_connect.feedback.as_ref(), |this, res| {
                        let (tone, text) = match res {
                            Ok(ok) => (StatusTone::Success, ok.clone()),
                            Err(err) => (StatusTone::Danger, err.clone()),
                        };
                        this.child(status_notice(tone, text, true, cx))
                    }),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_secondary)
                            .child(i18n::format_discovered_devices_count(
                                locale,
                                discovered.len(),
                            )),
                    )
                    .when(discovered.is_empty(), |this| {
                        this.child(
                            div()
                                .p_3()
                                .rounded(px(8.))
                                .bg(p.main_bg)
                                .text_xs()
                                .text_color(p.text_tertiary)
                                .child(tr(locale, TextKey::NoDiscoveredDevicesHint)),
                        )
                    })
                    .when(!discovered.is_empty(), |this| {
                        this.child(
                            v_flex()
                                .id("manual-peer-discovered-scroll")
                                .w_full()
                                .max_h(px(200.))
                                .gap_2()
                                .overflow_y_scrollbar()
                                .children(discovered.iter().enumerate().map(|(ix, hmd)| {
                                    let title =
                                        discovered_headset_display_title_for_locale(hmd, locale);
                                    let target = format!("{}:{}", hmd.peer_ip, hmd.tcp_port);
                                    let connected =
                                        is_discovered_headset_connected(hmd, conn_state);
                                    h_flex()
                                        .w_full()
                                        .flex_shrink_0()
                                        .items_center()
                                        .justify_between()
                                        .gap_3()
                                        .px_3()
                                        .py_2()
                                        .rounded(px(8.))
                                        .bg(p.main_bg)
                                        .border_1()
                                        .border_color(p.card_border)
                                        .child(
                                            v_flex()
                                                .min_w_0()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(p.text_primary)
                                                        .truncate()
                                                        .child(title),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_features(tabular_nums_features())
                                                        .text_color(p.text_tertiary)
                                                        .child(target.clone()),
                                                ),
                                        )
                                        .child(
                                            native_secondary_button(
                                                ("btn-discovered-connect", ix),
                                                p,
                                            )
                                            .xsmall()
                                            .rounded_full()
                                            .label(if connected {
                                                tr(locale, TextKey::BtnConnected)
                                            } else {
                                                tr(locale, TextKey::BtnClickToConnect)
                                            })
                                            .disabled(
                                                !online
                                                    || connected
                                                    || view.manual_connect.in_flight,
                                            )
                                            .on_click(
                                                cx.listener(move |view, _, window, cx| {
                                                    view.fill_manual_ip_target(&target, window, cx);
                                                    view.submit_manual_ip_probe(cx);
                                                }),
                                            ),
                                        )
                                })),
                        )
                    }),
            ),
    )
}
