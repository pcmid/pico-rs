use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::{UiLocale, friendly_headset_name};

use super::{modal_dual_buttons, modal_pill_primary, modal_pill_secondary, native_modal_shell};
use crate::i18n::{self, TextKey, tr};
use crate::state::{
    LocalIpv4Interface, WirelessConfirmModalView, discovered_headset_display_title_for_locale,
    is_discovered_headset_connected,
};
use crate::ui::ControlPanelView;
use crate::ui::theme::{
    NativePalette, StatusTone, native_primary_button, native_secondary_button, status_notice,
    status_pill, tabular_nums_features,
};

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

pub(super) fn render_local_ip_list_modal(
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

pub(super) fn render_manual_peer_connect_modal(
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
