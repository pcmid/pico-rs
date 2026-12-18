use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::{
    ActiveStreamingMode, AuthorizedSessionView, ConnectionStateView, friendly_headset_name,
};

use crate::i18n::{self, TextKey, tr};
use crate::state::{
    AgentServiceStatus, TrackingMonitorSnapshot, UiModalState,
    compute_disconnect_control_for_locale, detect_pc_network_mode_for_locale, format_bitrate_kbps,
    format_desktop_display_fps, format_desktop_perf_link_telemetry,
};
use crate::ui::ControlPanelView;
use crate::ui::icons::{
    COMPUTER_WIREFRAME_SVG, DP_CARD_SVG, HEADSET_WIREFRAME_SVG, LEFT_CONTROLLER_SVG,
    RIGHT_CONTROLLER_SVG, USB_CARD_SVG, WIFI_CARD_SVG, custom_svg_icon,
};
use crate::ui::theme::{
    NativePalette, StatusTone, battery_bar, native_disconnect_button, native_primary_button,
    status_notice, tabular_nums_features,
};

/// 渲染原生 Windows PICO Connect v20.6.7.8 风格的「设备」页：
/// - 后台未运行态：内联白色引导卡 + 深炭黑「启动后台服务」主胶囊按钮；
/// - 未连接态：双设备线框 + 3 点呼吸动画 + `等待一体机接入` + 3 张 `200×150px` 并排连接卡；
/// - 已连接态：下移 `36px` 顶栏（居中头显友好名 + 红字断开胶囊）+ 左手柄/头戴/右手柄三电量展示 +
///   底部 `654px` 性能面板（Windows 专属「游戏串流性能面板」开关 + 桌面活跃态双三列参数网格）。
pub fn render_device_page(
    view: &ControlPanelView,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let p = NativePalette::current();
    let service = view.service_status();

    let body = if !service.is_online() {
        render_agent_offline_device_state(view, service, p, cx).into_any_element()
    } else {
        match &view.snapshot.state.connection_state {
            ConnectionStateView::Authorized(session) => {
                render_connected_device_state(view, session, p, cx).into_any_element()
            }
            _ => render_waiting_device_state(view, p, cx).into_any_element(),
        }
    };

    v_flex()
        .id("device-scroll-area")
        .size_full()
        .min_h_0()
        .overflow_y_scrollbar()
        .child(body)
}

fn render_agent_offline_device_state(
    view: &ControlPanelView,
    service: AgentServiceStatus,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let locale = view.current_locale();
    let starting = view.agent_control.is_starting();
    let stopping = view.agent_control.is_stopping();
    let can_start = view.agent_control.can_start(&view.link_status);
    let agent_error = view.agent_control.last_error_for_locale(locale);
    let agent_notice = view.agent_control.last_notice_for_locale(locale);
    let has_err = agent_error.is_some();

    let (title, desc) = match service {
        AgentServiceStatus::Starting => (
            tr(locale, TextKey::OfflineStartingTitle),
            tr(locale, TextKey::OfflineStartingBody),
        ),
        AgentServiceStatus::Stopping => (
            tr(locale, TextKey::OfflineStoppingTitle),
            tr(locale, TextKey::OfflineStoppingBody),
        ),
        AgentServiceStatus::Stopped => (
            tr(locale, TextKey::OfflineStoppedTitle),
            tr(locale, TextKey::OfflineStoppedBody),
        ),
        AgentServiceStatus::Offline | AgentServiceStatus::Online => (
            tr(locale, TextKey::OfflineNotStartedTitle),
            tr(locale, TextKey::OfflineNotStartedBody),
        ),
    };

    v_flex()
        .flex_1()
        .w_full()
        .items_center()
        .justify_center()
        .px_8()
        .child(
            v_flex()
                .w_full()
                .max_w(px(500.))
                .items_center()
                .gap_5()
                .p_8()
                .rounded(px(16.))
                .bg(p.card_bg)
                .border_1()
                .border_color(p.card_border)
                .child(custom_svg_icon(
                    HEADSET_WIREFRAME_SVG,
                    px(68.),
                    px(68.),
                    p.text_secondary,
                ))
                .child(
                    v_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_lg()
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text_primary)
                                .text_center()
                                .child(title),
                        )
                        .child(
                            div()
                                .max_w(px(380.))
                                .text_xs()
                                .text_color(p.text_secondary)
                                .text_center()
                                .child(desc),
                        ),
                )
                .when_some(agent_error, |this, err| {
                    this.child(status_notice(StatusTone::Danger, err, true, cx))
                })
                .when(!has_err, |this| {
                    this.when_some(agent_notice, |inner, notice| {
                        inner.child(status_notice(
                            StatusTone::Neutral,
                            notice.to_owned(),
                            true,
                            cx,
                        ))
                    })
                })
                .child(
                    native_primary_button("btn-device-start-agent", p)
                        .h(px(48.))
                        .px_8()
                        .rounded_full()
                        .label(if starting {
                            tr(locale, TextKey::BtnStarting)
                        } else if stopping {
                            tr(locale, TextKey::BtnStopping)
                        } else if has_err {
                            tr(locale, TextKey::BtnRetryStartAgent)
                        } else {
                            tr(locale, TextKey::BtnStartAgent)
                        })
                        .loading(starting || stopping)
                        .disabled(starting || stopping || !can_start)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.trigger_start_agent(cx);
                        })),
                ),
        )
}

fn render_waiting_device_state(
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

fn render_connected_device_state(
    view: &ControlPanelView,
    session: &AuthorizedSessionView,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let locale = view.current_locale();
    let daemon = &view.snapshot.state;
    let disconnect_ctrl = compute_disconnect_control_for_locale(&view.link_status, daemon, locale);
    let online = view.service_status().allows_mutations();
    let friendly_name = friendly_headset_name(&session.hmd_name);
    let conn_type_label = if session.is_dp_vr {
        tr(locale, TextKey::ConnTypeDp)
    } else {
        tr(locale, TextKey::ConnTypeWifi)
    };
    let conn_type_svg = if session.is_dp_vr {
        DP_CARD_SVG
    } else {
        WIFI_CARD_SVG
    };

    let stream = TrackingMonitorSnapshot::effective_streaming(
        daemon,
        view.latest_streaming_telemetry.as_ref(),
        view.service_status().is_online(),
    );
    let is_desktop_active = stream.mode == ActiveStreamingMode::Desktop;
    let perf_panel_checked = view.settings.draft_streaming.game_performance_panel;

    let pc_net_mode = detect_pc_network_mode_for_locale(
        &view.local_interfaces,
        daemon.manual_detect_endpoint.as_deref(),
        locale,
    );
    let gpu_name_full = daemon
        .host_gpu_name
        .clone()
        .unwrap_or_else(|| "N/A".to_owned());

    v_flex()
        .flex_1()
        .w_full()
        .items_center()
        .justify_between()
        .px(px(32.))
        .pt(px(0.))
        .pb(if is_desktop_active { px(16.) } else { px(20.) })
        // 顶栏（配合主区顶部 40px 窗口按钮栏避让，三栏 129px | 1fr | 129px）
        .child(
            h_flex()
                .w_full()
                .max_w(px(654.))
                .h(if is_desktop_active { px(62.) } else { px(76.) })
                .items_center()
                .child(div().w(px(129.)).flex_shrink_0())
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(24.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text_primary)
                                .truncate()
                                .child(friendly_name),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .child(custom_svg_icon(
                                    conn_type_svg,
                                    px(15.),
                                    px(15.),
                                    p.text_tertiary,
                                ))
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(p.text_tertiary)
                                        .child(conn_type_label),
                                ),
                        ),
                )
                .child(
                    h_flex().w(px(129.)).flex_shrink_0().justify_end().child(
                        native_disconnect_button("btn-connected-disconnect", p)
                            .h(px(44.))
                            .px_6()
                            .rounded_full()
                            .label(if view.disconnect_in_flight {
                                tr(locale, TextKey::BtnDisconnecting)
                            } else {
                                disconnect_ctrl.button_label
                            })
                            .loading(view.disconnect_in_flight)
                            .disabled(
                                !online || !disconnect_ctrl.enabled || view.disconnect_in_flight,
                            )
                            .tooltip(disconnect_ctrl.hint)
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.trigger_disconnect(cx);
                            })),
                    ),
                ),
        )
        // 中部三设备电量展示区（左手柄 + 头戴 211px + 右手柄）
        .child(
            h_flex()
                .w_full()
                .max_w(px(654.))
                .items_end()
                .justify_center()
                .gap(px(36.))
                .py(if is_desktop_active { px(2.) } else { px(8.) })
                .child(render_device_battery_slot(
                    LEFT_CONTROLLER_SVG,
                    px(116.),
                    if is_desktop_active { px(46.) } else { px(56.) },
                    is_desktop_active,
                    session.left_controller_battery_percent,
                    tr(locale, TextKey::LeftController),
                    p,
                ))
                .child(render_device_battery_slot(
                    HEADSET_WIREFRAME_SVG,
                    px(211.),
                    if is_desktop_active { px(62.) } else { px(96.) },
                    is_desktop_active,
                    session.hmd_battery_percent,
                    tr(locale, TextKey::Headset),
                    p,
                ))
                .child(render_device_battery_slot(
                    RIGHT_CONTROLLER_SVG,
                    px(116.),
                    if is_desktop_active { px(46.) } else { px(56.) },
                    is_desktop_active,
                    session.right_controller_battery_percent,
                    tr(locale, TextKey::RightController),
                    p,
                )),
        )
        // 底部 654px 面板：严格还原原生 Windows 结构（顶行仅「游戏串流性能面板」开关 + 桌面活跃态双三列参数网格）
        .child(
            v_flex()
                .w_full()
                .max_w(px(654.))
                .rounded(px(12.))
                .bg(p.card_bg)
                .border_1()
                .border_color(p.card_border)
                .child(
                    h_flex()
                        .w_full()
                        .h(if is_desktop_active { px(50.) } else { px(60.) })
                        .px_5()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_primary)
                                .child(tr(locale, TextKey::GamePerfPanelToggle)),
                        )
                        .child(
                            Switch::new("sw-device-game-perf-panel")
                                .checked(perf_panel_checked)
                                .color(p.switch_blue)
                                .disabled(!online)
                                .accessibility_label(tr(locale, TextKey::GamePerfPanelToggle))
                                .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                    let val = *checked;
                                    view.mutate_streaming_immediate(
                                        move |s| s.game_performance_panel = val,
                                        cx,
                                    );
                                })),
                        ),
                )
                .when(is_desktop_active, |panel| {
                    let cur_br = format_bitrate_kbps(stream.push_bitrate_kbps);
                    let max_br = if stream.abr_active && stream.abr_ceiling_bitrate_kbps > 0 {
                        format!(
                            "{} / {}",
                            format_bitrate_kbps(stream.target_bitrate_kbps),
                            format_bitrate_kbps(stream.abr_ceiling_bitrate_kbps)
                        )
                    } else {
                        format_bitrate_kbps(stream.target_bitrate_kbps)
                    };
                    let link_perf = format_desktop_perf_link_telemetry(&stream, locale);
                    let fps_badge = i18n::format_desktop_fps_badge(
                        locale,
                        stream.push_fps,
                        stream.target_fps,
                        stream.hmd_reported_fps,
                    );
                    let displays = &stream.desktop_displays;
                    let gpu_tooltip = gpu_name_full.clone();

                    panel.child(div().w_full().h(px(1.)).bg(p.divider)).child(
                        v_flex()
                            .w_full()
                            .px_5()
                            .py(px(10.))
                            .gap(px(10.))
                            // 段落 1：桌面串流性能面板（3 列带 1px 竖分隔线）
                            .child(
                                v_flex()
                                    .w_full()
                                    .gap_1p5()
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.text_primary)
                                                    .child(tr(
                                                        locale,
                                                        TextKey::DesktopPerfPanelTitle,
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .font_features(tabular_nums_features())
                                                    .text_color(p.text_tertiary)
                                                    .truncate()
                                                    .child(fps_badge),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .items_stretch()
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .pr_2()
                                                    .gap_1()
                                                    .child(perf_kv_row(
                                                        tr(locale, TextKey::PerfCurrentBitrate),
                                                        cur_br,
                                                        p,
                                                    ))
                                                    .child(perf_kv_row(
                                                        tr(locale, TextKey::PerfMaxBitrate),
                                                        max_br,
                                                        p,
                                                    ))
                                                    .child(perf_kv_row(
                                                        tr(locale, TextKey::PerfWiredBandwidth),
                                                        link_perf.wired_bandwidth,
                                                        p,
                                                    )),
                                            )
                                            .child(div().w(px(1.)).bg(p.divider))
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .px_2()
                                                    .gap_1()
                                                    .child(perf_kv_row(
                                                        tr(locale, TextKey::PerfWifiBand),
                                                        link_perf.wifi_band,
                                                        p,
                                                    ))
                                                    .child(perf_kv_row(
                                                        tr(locale, TextKey::PerfWifiBandwidth),
                                                        link_perf.wifi_bandwidth,
                                                        p,
                                                    ))
                                                    .child(perf_kv_row(
                                                        tr(locale, TextKey::PerfNetworkStrength),
                                                        link_perf.network_strength,
                                                        p,
                                                    )),
                                            )
                                            .child(div().w(px(1.)).bg(p.divider))
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .pl_2()
                                                    .gap_1()
                                                    .child(perf_kv_row(
                                                        tr(locale, TextKey::PerfPcNetworkMode),
                                                        pc_net_mode.to_owned(),
                                                        p,
                                                    ))
                                                    .child(
                                                        h_flex()
                                                            .id("connected-gpu-name-row")
                                                            .w_full()
                                                            .items_center()
                                                            .justify_between()
                                                            .gap_1()
                                                            .tooltip(move |window, cx| {
                                                                Tooltip::new(gpu_tooltip.clone())
                                                                    .build(window, cx)
                                                            })
                                                            .child(
                                                                div()
                                                                    .text_size(px(11.))
                                                                    .text_color(p.text_tertiary)
                                                                    .flex_shrink_0()
                                                                    .child(tr(
                                                                        locale,
                                                                        TextKey::PerfGpuModel,
                                                                    )),
                                                            )
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .text_size(px(11.))
                                                                    .font_weight(FontWeight::MEDIUM)
                                                                    .text_color(p.text_primary)
                                                                    .text_right()
                                                                    .truncate()
                                                                    .child(gpu_name_full),
                                                            ),
                                                    ),
                                            ),
                                    ),
                            )
                            .child(div().w_full().h(px(1.)).bg(p.divider))
                            // 段落 2：桌面串流屏幕参数（固定 3 列对应最多 3 块屏幕）
                            .child(
                                v_flex()
                                    .w_full()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_primary)
                                            .child(tr(locale, TextKey::DesktopScreenParamsTitle)),
                                    )
                                    .child(h_flex().w_full().items_stretch().children(
                                        (0..3).flat_map(|col_idx| {
                                            let mut out: Vec<AnyElement> = Vec::new();
                                            if col_idx > 0 {
                                                out.push(
                                                    div()
                                                        .w(px(1.))
                                                        .bg(p.divider)
                                                        .into_any_element(),
                                                );
                                            }
                                            let col = if let Some(disp) = displays.get(col_idx) {
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .px(px(if col_idx == 1 { 12. } else { 0. }))
                                                    .when(col_idx == 0, |d| d.pr_3())
                                                    .when(col_idx == 2, |d| d.pl_3())
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .text_size(px(11.))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(p.text_primary)
                                                            .truncate()
                                                            .child(disp.display_name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(11.))
                                                            .font_features(tabular_nums_features())
                                                            .text_color(p.text_secondary)
                                                            .child(format!(
                                                                "{} x {}",
                                                                disp.width, disp.height
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(11.))
                                                            .font_features(tabular_nums_features())
                                                            .text_color(p.text_tertiary)
                                                            .child(format_desktop_display_fps(
                                                                disp,
                                                            )),
                                                    )
                                            } else {
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(
                                                        div()
                                                            .text_size(px(11.))
                                                            .text_color(p.text_tertiary)
                                                            .child(tr(
                                                                locale,
                                                                TextKey::NonePlaceholder,
                                                            )),
                                                    )
                                            };
                                            out.push(col.into_any_element());
                                            out
                                        }),
                                    )),
                            ),
                    )
                }),
        )
}

fn render_device_battery_slot(
    svg_bytes: &[u8],
    slot_width: Pixels,
    icon_size: Pixels,
    compact: bool,
    percent: Option<u8>,
    label: &'static str,
    p: NativePalette,
) -> impl IntoElement {
    let pct_text = percent
        .map(|v| format!("{}%", v.min(100)))
        .unwrap_or_else(|| "--%".to_owned());

    v_flex()
        .w(slot_width)
        .items_center()
        .gap(if compact { px(5.) } else { px(8.) })
        .child(custom_svg_icon(
            svg_bytes,
            icon_size,
            icon_size,
            p.text_primary,
        ))
        .child(battery_bar(percent, p))
        .child(
            div()
                .text_size(px(20.))
                .font_weight(FontWeight::EXTRA_BOLD)
                .font_features(tabular_nums_features())
                .text_color(if percent.is_some() {
                    p.text_primary
                } else {
                    p.text_tertiary
                })
                .child(pct_text),
        )
        .child(
            div()
                .text_sm()
                .whitespace_nowrap()
                .text_color(p.text_tertiary)
                .child(label),
        )
}

fn perf_kv_row(label: &'static str, value: String, p: NativePalette) -> impl IntoElement {
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_1()
        .child(
            div()
                .text_size(px(11.))
                .text_color(p.text_tertiary)
                .flex_shrink_0()
                .child(label),
        )
        .child(
            div()
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .font_features(tabular_nums_features())
                .text_color(p.text_primary)
                .truncate()
                .child(value),
        )
}
