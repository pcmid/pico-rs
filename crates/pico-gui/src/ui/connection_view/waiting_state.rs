use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::*;
use pico_ipc::control::ConnectionStateView;

use crate::i18n::{self, TextKey, tr};
use crate::state::UiModalState;
use crate::ui::ControlPanelView;
use crate::ui::icons::{
    COMPUTER_WIREFRAME_SVG, DP_CARD_SVG, HEADSET_WIREFRAME_SVG, USB_CARD_SVG, WIFI_CARD_SVG,
    custom_svg_icon,
};
use crate::ui::theme::{NativePalette, tabular_nums_features};

pub(super) fn render_waiting_device_state(
    view: &ControlPanelView,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let locale = view.current_locale();
    let state = &view.snapshot.state;
    let active_dot = (view.pulse_tick % 3) as usize;
    let endpoint_display = state
        .manual_detect_endpoint
        .clone()
        .unwrap_or_else(|| tr(locale, TextKey::FetchingLocalIp).to_owned());
    let has_multiple_ips = view.local_interfaces.len() > 1;
    let primary_iface_label = view
        .local_interfaces
        .first()
        .map(|i| i.iface_name.clone())
        .unwrap_or_else(|| tr(locale, TextKey::LanLabel).to_owned());
    let drm_lease_count = state
        .host_capabilities
        .direct_display
        .leasable_connector_count;

    let subtitle_text = match &state.connection_state {
        ConnectionStateView::HandshakingCh0 => tr(locale, TextKey::WaitingSubHandshaking),
        ConnectionStateView::Ch1Idle => tr(locale, TextKey::WaitingSubCh1Idle),
        ConnectionStateView::AwaitingWirelessConfirm(_) => {
            tr(locale, TextKey::WaitingSubAwaitingConfirm)
        }
        _ => tr(locale, TextKey::WaitingSubDefault),
    };

    v_flex()
        .flex_1()
        .w_full()
        .items_center()
        .justify_between()
        .pt(px(56.))
        .pb(px(36.))
        .px(px(36.))
        // 上半区：双设备线框 + 3 点呼吸动画 + 主副标题
        .child(
            v_flex()
                .items_center()
                .gap_4()
                .child(
                    h_flex()
                        .items_center()
                        .gap_5()
                        .child(custom_svg_icon(
                            COMPUTER_WIREFRAME_SVG,
                            px(72.),
                            px(72.),
                            p.text_primary,
                        ))
                        .child(h_flex().items_center().gap_2().children((0..3).map(|idx| {
                            let is_active = idx == active_dot;
                            div().size(px(6.)).rounded_full().bg(if is_active {
                                p.switch_blue
                            } else {
                                p.battery_empty
                            })
                        })))
                        .child(custom_svg_icon(
                            HEADSET_WIREFRAME_SVG,
                            px(72.),
                            px(72.),
                            p.text_primary,
                        )),
                )
                .child(
                    v_flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .text_size(px(18.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text_primary)
                                .child(tr(locale, TextKey::ConnWaiting)),
                        )
                        .child(
                            div()
                                .max_w(px(580.))
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_secondary)
                                .text_center()
                                .child(subtitle_text),
                        ),
                ),
        )
        // 下半区：3 张 200×150px 并排连接方式圆角卡片
        .child(
            v_flex()
                .items_center()
                .gap_3p5()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_secondary)
                        .child(tr(locale, TextKey::ConnectMethodsHeading)),
                )
                .child(
                    h_flex()
                        .items_stretch()
                        .justify_center()
                        .gap(px(12.))
                        // 卡片 1：Wi-Fi 连接
                        .child(
                            v_flex()
                                .w(px(200.))
                                .min_h(px(150.))
                                .p_3p5()
                                .justify_between()
                                .gap_2()
                                .rounded(px(12.))
                                .bg(p.card_bg)
                                .border_1()
                                .border_color(p.card_border)
                                .child(
                                    v_flex()
                                        .w_full()
                                        .min_w_0()
                                        .gap_1p5()
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .min_w_0()
                                                .items_center()
                                                .gap_1p5()
                                                .child(div().flex_shrink_0().child(
                                                    custom_svg_icon(
                                                        WIFI_CARD_SVG,
                                                        px(18.),
                                                        px(18.),
                                                        p.text_primary,
                                                    ),
                                                ))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_sm()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(p.text_primary)
                                                        .child(tr(
                                                            locale,
                                                            TextKey::WifiConnectTitle,
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(p.text_secondary)
                                                .child(tr(locale, TextKey::WifiConnectDesc)),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .w_full()
                                        .min_w_0()
                                        .gap_1()
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .min_w_0()
                                                .items_center()
                                                .justify_between()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .text_size(px(11.))
                                                        .text_color(p.text_tertiary)
                                                        .truncate()
                                                        .child(primary_iface_label),
                                                )
                                                .child(if has_multiple_ips {
                                                    div()
                                                        .id("link-view-local-ips")
                                                        .flex_shrink_0()
                                                        .text_size(px(11.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(p.link_blue)
                                                        .cursor_pointer()
                                                        .hover(|s| s.underline())
                                                        .on_click(cx.listener(|view, _, _, cx| {
                                                            view.open_local_ip_list_modal(cx);
                                                        }))
                                                        .child(tr(locale, TextKey::ViewIpAddresses))
                                                        .into_any_element()
                                                } else {
                                                    div()
                                                        .flex_shrink_0()
                                                        .text_size(px(11.))
                                                        .font_features(tabular_nums_features())
                                                        .text_color(p.text_primary)
                                                        .child(endpoint_display)
                                                        .into_any_element()
                                                }),
                                        )
                                        .child(
                                            div()
                                                .id("link-manual-peer-connect")
                                                .w_full()
                                                .min_w_0()
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.link_blue)
                                                .cursor_pointer()
                                                .hover(|s| s.underline())
                                                .on_click(cx.listener(|view, _, _, cx| {
                                                    view.open_modal(
                                                        UiModalState::ManualPeerConnect,
                                                        cx,
                                                    );
                                                }))
                                                .child(tr(locale, TextKey::ConnectHeadsetIpLink)),
                                        ),
                                ),
                        )
                        // 卡片 2：DP 连接
                        .child(
                            v_flex()
                                .w(px(200.))
                                .min_h(px(150.))
                                .p_3p5()
                                .justify_between()
                                .gap_2()
                                .rounded(px(12.))
                                .bg(p.card_bg)
                                .border_1()
                                .border_color(p.card_border)
                                .child(
                                    v_flex()
                                        .w_full()
                                        .min_w_0()
                                        .gap_1p5()
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .min_w_0()
                                                .items_center()
                                                .gap_1p5()
                                                .child(div().flex_shrink_0().child(
                                                    custom_svg_icon(
                                                        DP_CARD_SVG,
                                                        px(18.),
                                                        px(18.),
                                                        p.text_primary,
                                                    ),
                                                ))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_sm()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(p.text_primary)
                                                        .child(tr(locale, TextKey::DpConnectTitle)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(p.text_secondary)
                                                .child(tr(locale, TextKey::DpConnectDesc)),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .text_size(px(11.))
                                        .text_color(p.text_tertiary)
                                        .child(i18n::format_dp_connect_m3_note(
                                            locale,
                                            drm_lease_count,
                                        )),
                                ),
                        )
                        // 卡片 3：USB 连接
                        .child(
                            v_flex()
                                .w(px(200.))
                                .min_h(px(150.))
                                .p_3p5()
                                .justify_between()
                                .gap_2()
                                .rounded(px(12.))
                                .bg(p.card_bg)
                                .border_1()
                                .border_color(p.card_border)
                                .child(
                                    v_flex()
                                        .w_full()
                                        .min_w_0()
                                        .gap_1p5()
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .min_w_0()
                                                .items_center()
                                                .gap_1p5()
                                                .child(div().flex_shrink_0().child(
                                                    custom_svg_icon(
                                                        USB_CARD_SVG,
                                                        px(18.),
                                                        px(18.),
                                                        p.text_primary,
                                                    ),
                                                ))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_sm()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(p.text_primary)
                                                        .child(tr(
                                                            locale,
                                                            TextKey::UsbConnectTitle,
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(p.text_secondary)
                                                .child(tr(locale, TextKey::UsbConnectDesc)),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .text_size(px(11.))
                                        .text_color(p.text_tertiary)
                                        .child(tr(locale, TextKey::UsbConnectM3Note)),
                                ),
                        ),
                ),
        )
}
