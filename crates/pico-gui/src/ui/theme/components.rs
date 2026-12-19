use gpui_kit::component::{Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::palette::{NativePalette, StatusTone, tabular_nums_features};

/// 分组拼接设置行在分组卡中的位置（首行上圆角 `8px`、中间直角、末行下圆角 `8px`、独立卡四角 `8px`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupedCardPos {
    Single,
    First,
    Middle,
    Last,
}

/// 构造原生分组拼接白色卡片行容器（组内行距配合外层 `gap(px(2.))`）。
pub fn grouped_card_row(pos: GroupedCardPos, p: NativePalette) -> Div {
    let base = v_flex()
        .w_full()
        .px_5()
        .py_3p5()
        .bg(p.card_bg)
        .border_1()
        .border_color(p.card_border);
    match pos {
        GroupedCardPos::Single => base.rounded(px(8.)),
        GroupedCardPos::First => base.rounded_t(px(8.)).rounded_b(px(0.)),
        GroupedCardPos::Middle => base.rounded(px(0.)),
        GroupedCardPos::Last => base.rounded_t(px(0.)).rounded_b(px(8.)),
    }
}

/// 原生 60×6px 电量进度条（`>20%` `#08CB6D`，`<=20%` `#FF5752`，`None` 灰色空条）。
pub fn battery_bar(percent: Option<u8>, p: NativePalette) -> impl IntoElement {
    let (fill_ratio, fill_color) = match percent {
        Some(pct) => {
            let clamped = pct.min(100);
            let color = if clamped > 20 {
                p.battery_ok
            } else {
                p.battery_low
            };
            (f32::from(clamped) / 100.0, color)
        }
        None => (0.0, p.battery_empty),
    };

    div()
        .w(px(60.))
        .h(px(6.))
        .rounded_full()
        .bg(p.battery_empty)
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(relative(fill_ratio))
                .rounded_full()
                .bg(fill_color),
        )
}

pub fn status_pill(label: impl Into<SharedString>, tone: StatusTone, cx: &App) -> impl IntoElement {
    let (bg, fg, border) = tone.colors(cx);
    h_flex()
        .flex_shrink_0()
        .items_center()
        .gap_1p5()
        .px_2p5()
        .py_1()
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(border)
        .child(div().size(px(7.)).rounded_full().bg(fg).flex_shrink_0())
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .font_features(tabular_nums_features())
                .whitespace_nowrap()
                .text_color(fg)
                .child(label.into()),
        )
}

pub fn status_banner_with_action(
    id: impl Into<ElementId>,
    tone: StatusTone,
    title: Option<SharedString>,
    message: impl Into<SharedString>,
    action: Option<AnyElement>,
    cx: &App,
) -> impl IntoElement {
    let (bg, fg, border) = tone.colors(cx);
    h_flex()
        .id(id)
        .role(Role::Alert)
        .w_full()
        .items_center()
        .justify_between()
        .gap_4()
        .px_4()
        .py_3()
        .rounded(px(10.))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_color(fg)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .items_start()
                .gap_3()
                .child(
                    div().mt(px(2.)).flex_shrink_0().child(
                        Icon::new(tone.icon_name())
                            .with_size(Size::Small)
                            .text_color(fg),
                    ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .when_some(title, |this, title| {
                            this.child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(title),
                            )
                        })
                        .child(div().text_sm().text_color(fg).child(message.into())),
                ),
        )
        .when_some(action, |this, btn| {
            this.child(div().flex_shrink_0().child(btn))
        })
}

pub fn status_banner(
    id: impl Into<ElementId>,
    tone: StatusTone,
    title: Option<SharedString>,
    message: impl Into<SharedString>,
    cx: &App,
) -> impl IntoElement {
    status_banner_with_action(id, tone, title, message, None, cx)
}

pub fn status_notice(
    tone: StatusTone,
    message: impl Into<SharedString>,
    compact: bool,
    cx: &App,
) -> impl IntoElement {
    let (bg, fg, border) = tone.colors(cx);
    div()
        .w_full()
        .when(compact, |d| d.p_2p5().rounded(px(8.)).text_xs())
        .when(!compact, |d| d.p_3().rounded(px(10.)).text_sm())
        .bg(bg)
        .border_1()
        .border_color(border)
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(message.into())
}

/// 浅色白卡容器（用于系统与诊断 / 帮助中心等独立卡片）。
pub fn section_card(_cx: &App) -> Div {
    let p = NativePalette::current();
    v_flex()
        .w_full()
        .gap_3p5()
        .p_5()
        .rounded(px(12.))
        .bg(p.card_bg)
        .border_1()
        .border_color(p.card_border)
}

pub fn section_header(
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    _cx: &App,
) -> impl IntoElement {
    let p = NativePalette::current();
    v_flex()
        .gap_1()
        .min_w_0()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_primary)
                .child(title.into()),
        )
        .child(
            div()
                .text_xs()
                .text_color(p.text_secondary)
                .child(subtitle.into()),
        )
}

pub fn metric_tile(
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    hint: Option<SharedString>,
    _cx: &App,
) -> impl IntoElement {
    let p = NativePalette::current();
    v_flex()
        .h_full()
        .min_w_0()
        .justify_between()
        .gap_1()
        .p_3()
        .rounded(px(8.))
        .bg(p.main_bg)
        .border_1()
        .border_color(p.card_border)
        .child(
            v_flex()
                .gap_0p5()
                .min_w_0()
                .child(
                    div()
                        .text_xs()
                        .text_color(p.text_secondary)
                        .whitespace_nowrap()
                        .truncate()
                        .child(label.into()),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .font_features(tabular_nums_features())
                        .text_color(p.text_primary)
                        .whitespace_nowrap()
                        .truncate()
                        .child(value.into()),
                ),
        )
        .when_some(hint, |this, text| {
            this.child(
                div()
                    .text_xs()
                    .text_color(p.text_tertiary)
                    .min_w_0()
                    .child(text),
            )
        })
}
