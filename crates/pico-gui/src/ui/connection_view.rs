mod connected_state;
mod waiting_state;

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::v_flex;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::ConnectionStateView;

use self::connected_state::render_connected_device_state;
use self::waiting_state::render_waiting_device_state;
use crate::i18n::{TextKey, tr};
use crate::state::AgentServiceStatus;
use crate::ui::ControlPanelView;
use crate::ui::icons::{HEADSET_WIREFRAME_SVG, custom_svg_icon};
use crate::ui::theme::{NativePalette, StatusTone, native_primary_button, status_notice};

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
