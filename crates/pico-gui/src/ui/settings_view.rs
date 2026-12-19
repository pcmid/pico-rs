mod audio_tab;
mod desktop_tab;
mod game_tab;
mod game_tab_advanced;
mod general_and_lab_tabs;

use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::UiLocale;

use self::audio_tab::render_audio_tab;
use self::desktop_tab::render_desktop_display_tab;
use self::game_tab::render_game_display_tab;
use self::general_and_lab_tabs::{render_general_tab, render_lab_tab};
use crate::i18n::{self, TextKey, tr};
use crate::state::{HostCapabilityGates, SettingsSubTab};
use crate::ui::ControlPanelView;
use crate::ui::theme::{
    NativeButton, NativePalette, StatusTone, native_secondary_button, status_notice,
};

/// 渲染原生 Windows PICO Connect v20.6.7.8 风格「设置」页：
/// - 顶部居中 5 胶囊二级导航：`桌面显示 | 游戏显示 | 音频 | 通用 | 实验室`；
/// - 居中限宽 `622px` 的分组拼接白色卡片流；
/// - 彻底无底部手动保存/放弃栏（开关与下拉即改即发，滑块防抖自动下发）。
pub fn render_settings_page(
    view: &ControlPanelView,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let p = NativePalette::current();
    let locale = view.current_locale();
    let active_tab = view.settings_sub_tab;
    let online = view.service_status().allows_mutations();
    let gates = HostCapabilityGates::from_capabilities_for_locale(
        &view.snapshot.state.host_capabilities,
        locale,
    );

    v_flex()
        .size_full()
        .min_h_0()
        .items_center()
        .pt(px(8.))
        // 顶部居中 5 胶囊分段导航栏（固定在顶部不随下方卡片滚出可视区）
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .justify_center()
                .pb_4()
                .px_6()
                .child(render_settings_segmented_bar(active_tab, locale, p, cx)),
        )
        // 滚动内容区（卡片流限宽 622px 居中）
        .child(
            div()
                .id("settings-scroll-area")
                .flex_1()
                .w_full()
                .min_h_0()
                .overflow_y_scrollbar()
                .child(
                    v_flex().w_full().items_center().px_6().pb_8().child(
                        v_flex()
                            .w_full()
                            .max_w(px(622.))
                            .gap_3()
                            .when(!online, |this| {
                                this.child(status_notice(
                                    StatusTone::Warning,
                                    tr(locale, TextKey::SettingsOfflineBanner),
                                    true,
                                    cx,
                                ))
                            })
                            .when_some(view.settings.validation_error.as_ref(), |this, err| {
                                this.child(status_notice(
                                    StatusTone::Danger,
                                    i18n::format_settings_validation_err(locale, err),
                                    true,
                                    cx,
                                ))
                            })
                            .when_some(view.settings.submit_feedback.as_ref(), |this, res| {
                                if let Err(err) = res {
                                    this.child(status_notice(
                                        StatusTone::Danger,
                                        err.clone(),
                                        true,
                                        cx,
                                    ))
                                } else {
                                    this
                                }
                            })
                            .child(match active_tab {
                                SettingsSubTab::DesktopDisplay => {
                                    render_desktop_display_tab(view, online, &gates, locale, p, cx)
                                        .into_any_element()
                                }
                                SettingsSubTab::GameDisplay => {
                                    render_game_display_tab(view, online, locale, p, cx)
                                        .into_any_element()
                                }
                                SettingsSubTab::Audio => {
                                    render_audio_tab(view, online, &gates, locale, p, cx)
                                        .into_any_element()
                                }
                                SettingsSubTab::General => {
                                    render_general_tab(view, online, &gates, locale, p, cx)
                                        .into_any_element()
                                }
                                SettingsSubTab::Lab => {
                                    render_lab_tab(view, online, locale, p, cx).into_any_element()
                                }
                            }),
                    ),
                ),
        )
}

fn render_settings_segmented_bar(
    active: SettingsSubTab,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    h_flex()
        .h(px(48.))
        .p(px(4.))
        .rounded(px(26.))
        .bg(p.segmented_track_bg)
        .items_center()
        .gap(px(2.))
        .children(
            SettingsSubTab::ALL
                .into_iter()
                .enumerate()
                .map(|(ix, tab)| {
                    let is_active = tab == active;
                    div()
                        .id(("settings-subtab", ix))
                        .w(px(114.))
                        .h(px(40.))
                        .rounded(px(20.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .when(is_active, |d| {
                            d.bg(p.segmented_active_bg)
                                .text_color(p.text_primary)
                                .font_weight(FontWeight::BOLD)
                                .shadow_xs()
                        })
                        .when(!is_active, |d| {
                            d.text_color(p.text_secondary)
                                .font_weight(FontWeight::MEDIUM)
                                .hover(|s| s.bg(p.nav_hover_bg).text_color(p.text_primary))
                        })
                        .text_sm()
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.switch_settings_sub_tab(tab, cx);
                        }))
                        .child(tab.title_for_locale(locale))
                }),
        )
}

pub(crate) fn setting_title_block(
    title: &'static str,
    subtitle: Option<&str>,
    disabled_reason: Option<&'static str>,
    locale: UiLocale,
    p: NativePalette,
) -> impl IntoElement {
    let is_disabled = disabled_reason.is_some();
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .child(
            div()
                .text_size(px(15.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if is_disabled {
                    p.text_tertiary
                } else {
                    p.text_primary
                })
                .child(title),
        )
        .when_some(subtitle, |col, text| {
            col.child(
                div()
                    .text_size(px(12.5))
                    .text_color(p.text_secondary)
                    .child(text.to_owned()),
            )
        })
        .when_some(disabled_reason, |col, reason| {
            col.child(
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(StatusTone::Warning.colors_for_mode(false).1)
                    .child(i18n::format_disabled_reason(locale, reason)),
            )
        })
}

struct DropdownOptionItem<T> {
    value: T,
    label: SharedString,
    subtitle: Option<SharedString>,
    selected: bool,
    disabled: bool,
}

struct SettingsDropdownSpec {
    popover_id: &'static str,
    trigger_id: &'static str,
    scroll_id: Option<&'static str>,
    opt_id_prefix: &'static str,
    menu_width: Pixels,
    label_medium_weight: bool,
    trigger_label: String,
    trigger_disabled: bool,
}

fn settings_dropdown_popover<T: Copy + 'static>(
    spec: SettingsDropdownSpec,
    options: Vec<DropdownOptionItem<T>>,
    weak_view: WeakEntity<ControlPanelView>,
    p: NativePalette,
    cx: &App,
    on_select: fn(&mut ControlPanelView, T, &mut Window, &mut Context<ControlPanelView>),
) -> Popover {
    Popover::new(spec.popover_id)
        .anchor(Anchor::TopRight)
        .trigger(dropdown_trigger_button(
            spec.trigger_id,
            spec.trigger_label,
            spec.trigger_disabled,
            p,
            cx,
        ))
        .content(move |_, _, pop_cx| {
            let pop_entity = pop_cx.entity().downgrade();
            let weak_inner = weak_view.clone();
            let list =
                v_flex()
                    .w(spec.menu_width)
                    .gap_0p5()
                    .children(options.iter().enumerate().map(|(ix, item)| {
                        let val = item.value;
                        let selected = item.selected;
                        let disabled = item.disabled;
                        let label = item.label.clone();
                        let subtitle = item.subtitle.clone();
                        let weak_click = weak_inner.clone();
                        let pop_click = pop_entity.clone();
                        h_flex()
                            .id((spec.opt_id_prefix, ix))
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .rounded(px(8.))
                            .when(selected, |d| d.bg(p.nav_active_bg))
                            .when(!disabled, |d| {
                                d.cursor_pointer().hover(|s| s.bg(p.nav_hover_bg)).on_click(
                                    move |_, window, cx| {
                                        if let Some(pop) = pop_click.upgrade() {
                                            pop.update(cx, |st, cx| st.dismiss(window, cx));
                                        }
                                        if let Some(v) = weak_click.upgrade() {
                                            v.update(cx, |this, cx| {
                                                on_select(this, val, window, cx)
                                            });
                                        }
                                    },
                                )
                            })
                            .when(disabled, |d| d.opacity(0.45))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .when(spec.label_medium_weight, |d| {
                                                d.font_weight(FontWeight::MEDIUM)
                                            })
                                            .text_color(if disabled {
                                                p.text_tertiary
                                            } else {
                                                p.text_primary
                                            })
                                            .child(label),
                                    )
                                    .when_some(subtitle, |col, sub| {
                                        col.child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(p.text_tertiary)
                                                .child(sub),
                                        )
                                    }),
                            )
                            .when(selected, |row| {
                                row.child(
                                    div().flex_shrink_0().child(
                                        Icon::new(IconName::Check)
                                            .with_size(Size::Small)
                                            .text_color(p.switch_blue),
                                    ),
                                )
                            })
                    }));
            if let Some(scroll_id) = spec.scroll_id {
                list.id(scroll_id)
                    .max_h(px(340.))
                    .overflow_y_scrollbar()
                    .into_any_element()
            } else {
                list.into_any_element()
            }
        })
}

pub(crate) fn dropdown_trigger_button(
    id: &'static str,
    label: String,
    disabled: bool,
    p: NativePalette,
    _cx: &App,
) -> NativeButton {
    native_secondary_button(id, p)
        .flex_shrink_0()
        .h(px(34.))
        .px_3p5()
        .rounded(px(8.))
        .disabled(disabled)
        .child(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .whitespace_nowrap()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if disabled {
                            p.text_tertiary
                        } else {
                            p.text_primary
                        })
                        .child(label),
                )
                .child(
                    Icon::new(IconName::ChevronDown)
                        .with_size(Size::XSmall)
                        .text_color(p.text_secondary),
                ),
        )
}
