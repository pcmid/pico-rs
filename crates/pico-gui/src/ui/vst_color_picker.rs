use gpui_kit::component::input::Input;
use gpui_kit::component::slider::Slider;
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::i18n::{TextKey, tr};
use crate::state::{VstColorPickerSession, hsv_to_rgb_unit};
use crate::ui::theme::{
    NativePalette, native_primary_button, native_secondary_button, srgb_hex, tabular_nums_features,
};
use crate::ui::{ControlPanelView, VstTrackDrag};

/// 将水平坐标在渐变轨道 `[left, left + width]` 内的位置归一化为 `0.0..=1.0`。
pub fn normalize_track_ratio(x_px: f32, track_left_px: f32, track_width_px: f32) -> f32 {
    if !x_px.is_finite()
        || !track_left_px.is_finite()
        || !track_width_px.is_finite()
        || track_width_px <= f32::EPSILON
    {
        return 0.0;
    }
    ((x_px - track_left_px) / track_width_px).clamp(0.0, 1.0)
}

/// 将色相轨道比例 `0.0..=1.0` 映射为色相角度 `0.0..=359.0`。
pub fn track_ratio_to_hue_deg(ratio: f32) -> f32 {
    if !ratio.is_finite() {
        return 0.0;
    }
    (ratio.clamp(0.0, 1.0) * 359.0).round().clamp(0.0, 359.0)
}

/// 将透明度轨道比例 `0.0..=1.0` 映射为透明度百分比 `0.0..=100.0`。
pub fn track_ratio_to_transparency_pct(ratio: f32) -> f64 {
    if !ratio.is_finite() {
        return 0.0;
    }
    (f64::from(ratio.clamp(0.0, 1.0)) * 100.0)
        .round()
        .clamp(0.0, 100.0)
}

fn unit_rgb_to_hsla(rgb: [f64; 3], alpha: f64) -> Hsla {
    Hsla::from(Rgba {
        r: rgb[0].clamp(0.0, 1.0) as f32,
        g: rgb[1].clamp(0.0, 1.0) as f32,
        b: rgb[2].clamp(0.0, 1.0) as f32,
        a: alpha.clamp(0.0, 1.0) as f32,
    })
}

/// 360×520px 原生风格 VST 环境透视拾色器弹窗：
/// - 顶部 2D 饱和度/明度色板（支持直接点击选择；选色圆环位于外层避免四角贴边裁切）
/// - 新旧颜色对比块 + 自绘色相 `H (0..359)` 彩虹滑轨与透明度 `T (0..100%)` 渐变滑轨（支持点击与按住水平拖拽）
/// - `R / G / B (0..255)` 与 `T (%)` 4 格数值输入
/// - 最多 10 个历史 + 预设色块
/// - `容差 (0..100 -> similarity 0..0.6)` 与 `平滑 (0..100 -> smoothness 0.0001..0.3)` 双滑块
/// - 底部 `取消`（完整回滚打开前快照）/ `确认`（将当前色压入 `history_colors` 队首并立即下发）
pub fn render_vst_color_picker_modal(
    view: &ControlPanelView,
    session: &VstColorPickerSession,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let p = NativePalette::current();
    let locale = view.current_locale();
    let hue_deg = session.hue_deg;
    let pure_hue = unit_rgb_to_hsla(hsv_to_rgb_unit(hue_deg, 1.0, 1.0), 1.0);
    let old_color = unit_rgb_to_hsla(session.initial_color, session.initial_transparency);
    let new_color = unit_rgb_to_hsla(session.draft.key_color, session.draft.transparency);
    let swatches = session.combined_swatches();
    let tol_pct = session.tolerance_pct() as u32;
    let smooth_pct = session.smooth_pct() as u32;

    // 12×8 网格构成交互式 2D 饱和度/明度色板（每格支持单击定位 (S, V)，外层独立叠加无裁切白圈指示）
    const GRID_COLS: usize = 12;
    const GRID_ROWS: usize = 8;
    let marker_left_pct = session.sat.clamp(0.0, 1.0);
    let marker_top_pct = (1.0 - session.val.clamp(0.0, 1.0)).clamp(0.0, 1.0);
    let hue_ratio = (hue_deg / 359.0).clamp(0.0, 1.0);
    let transparency_ratio = (f32::from(session.transparency_pct()) / 100.0).clamp(0.0, 1.0);
    let hue_bounds_cell = view.vst_hue_track_bounds.clone();
    let transparency_bounds_cell = view.vst_transparency_track_bounds.clone();
    let current_key_rgb = session.draft.key_color;

    div()
        .id("vst-color-picker-backdrop")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(p.modal_backdrop)
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_move(cx.listener(|view, ev: &MouseMoveEvent, window, cx| {
            if view.vst_dragging_track.is_some() {
                if ev.pressed_button == Some(MouseButton::Left) {
                    view.vst_picker_drag_track(ev.position.x, window, cx);
                } else {
                    view.vst_picker_stop_track_drag();
                }
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|view, _, _, _| {
                view.vst_picker_stop_track_drag();
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(|view, _, _, _| {
                view.vst_picker_stop_track_drag();
            }),
        )
        .child(
            v_flex()
                .id("vst-color-picker-dialog")
                .w(px(360.))
                .h(px(520.))
                .p_4()
                .gap_3()
                .rounded(px(16.))
                .bg(p.modal_surface)
                .border_1()
                .border_color(p.card_border)
                .shadow_lg()
                // 标题
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text_primary)
                                .child(tr(locale, TextKey::VstPickerTitle)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_features(tabular_nums_features())
                                .text_color(p.text_secondary)
                                .child(format!(
                                    "H {:.0}° · T {}%",
                                    hue_deg.round(),
                                    session.transparency_pct()
                                )),
                        ),
                )
                // 2D 饱和度/明度交互色板（渐变层独立 overflow_hidden，选色圆环在外层叠加避免四角裁切）
                .child(
                    div()
                        .id("vst-sv-canvas-wrapper")
                        .relative()
                        .w_full()
                        .h(px(136.))
                        .child(
                            div()
                                .id("vst-sv-canvas")
                                .size_full()
                                .rounded(px(8.))
                                .overflow_hidden()
                                .border_1()
                                .border_color(p.card_border)
                                .bg(pure_hue)
                                .child({
                                    let mut grid = v_flex().size_full();
                                    for row in 0..GRID_ROWS {
                                        let v_val = 1.0 - (row as f32 + 0.5) / (GRID_ROWS as f32);
                                        let mut row_el = h_flex().flex_1().w_full();
                                        for col in 0..GRID_COLS {
                                            let s_val = (col as f32 + 0.5) / (GRID_COLS as f32);
                                            let cell_rgb = hsv_to_rgb_unit(hue_deg, s_val, v_val);
                                            let cell_color = unit_rgb_to_hsla(cell_rgb, 1.0);
                                            row_el = row_el.child(
                                                div()
                                                    .id(("vst-sv-cell", row * GRID_COLS + col))
                                                    .flex_1()
                                                    .h_full()
                                                    .bg(cell_color)
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        move |view, _, window, cx| {
                                                            view.vst_picker_select_sv(
                                                                s_val, v_val, window, cx,
                                                            );
                                                        },
                                                    )),
                                            );
                                        }
                                        grid = grid.child(row_el);
                                    }
                                    grid
                                }),
                        )
                        .child(
                            div()
                                .id("vst-sv-marker")
                                .absolute()
                                .left(relative(marker_left_pct))
                                .top(relative(marker_top_pct))
                                .ml(px(-7.))
                                .mt(px(-7.))
                                .size(px(14.))
                                .rounded_full()
                                .border_1()
                                .border_color(gpui_kit::black().opacity(0.35))
                                .shadow_sm()
                                .child(
                                    div()
                                        .size_full()
                                        .rounded_full()
                                        .border_2()
                                        .border_color(srgb_hex(0xFFFFFF))
                                        .bg(unit_rgb_to_hsla(session.draft.key_color, 1.0)),
                                ),
                        ),
                )
                // 新旧对比块 + 自绘 H / T 双渐变滑轨（无上游 Slider 黑色实心激活条遮挡）
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_3()
                        .child(
                            v_flex()
                                .w(px(44.))
                                .h(px(48.))
                                .rounded(px(8.))
                                .overflow_hidden()
                                .border_1()
                                .border_color(p.card_border)
                                .flex_shrink_0()
                                .child(div().flex_1().w_full().bg(new_color))
                                .child(div().flex_1().w_full().bg(old_color)),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                // H 色相渐变轨道
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .w(px(16.))
                                                .flex_shrink_0()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text_secondary)
                                                .child("H"),
                                        )
                                        .child(
                                            div()
                                                .id("vst-hue-track")
                                                .relative()
                                                .flex_1()
                                                .h(px(20.))
                                                .flex()
                                                .items_center()
                                                .cursor_pointer()
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(
                                                        |view, ev: &MouseDownEvent, window, cx| {
                                                            view.vst_picker_start_track_drag(
                                                                VstTrackDrag::Hue,
                                                                ev.position.x,
                                                                window,
                                                                cx,
                                                            );
                                                            cx.stop_propagation();
                                                        },
                                                    ),
                                                )
                                                .child(
                                                    canvas(
                                                        move |bounds, _, _| {
                                                            hue_bounds_cell.set(bounds);
                                                        },
                                                        |_, _, _, _| {},
                                                    )
                                                    .absolute()
                                                    .inset_0(),
                                                )
                                                .child(
                                                    h_flex()
                                                        .w_full()
                                                        .h(px(10.))
                                                        .rounded_full()
                                                        .overflow_hidden()
                                                        .border_1()
                                                        .border_color(p.card_border)
                                                        .children((0..36).map(|step| {
                                                            let deg =
                                                                (step as f32) * (360.0 / 36.0);
                                                            div().flex_1().h_full().bg(
                                                                unit_rgb_to_hsla(
                                                                    hsv_to_rgb_unit(deg, 1.0, 1.0),
                                                                    1.0,
                                                                ),
                                                            )
                                                        })),
                                                )
                                                .child(render_gradient_track_thumb(
                                                    "vst-hue-thumb",
                                                    hue_ratio,
                                                    pure_hue,
                                                )),
                                        ),
                                )
                                // T 透明度渐变轨道
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .w(px(16.))
                                                .flex_shrink_0()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text_secondary)
                                                .child("T"),
                                        )
                                        .child(
                                            div()
                                                .id("vst-transparency-track")
                                                .relative()
                                                .flex_1()
                                                .h(px(20.))
                                                .flex()
                                                .items_center()
                                                .cursor_pointer()
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(
                                                        |view, ev: &MouseDownEvent, window, cx| {
                                                            view.vst_picker_start_track_drag(
                                                                VstTrackDrag::Transparency,
                                                                ev.position.x,
                                                                window,
                                                                cx,
                                                            );
                                                            cx.stop_propagation();
                                                        },
                                                    ),
                                                )
                                                .child(
                                                    canvas(
                                                        move |bounds, _, _| {
                                                            transparency_bounds_cell.set(bounds);
                                                        },
                                                        |_, _, _, _| {},
                                                    )
                                                    .absolute()
                                                    .inset_0(),
                                                )
                                                .child(
                                                    div()
                                                        .relative()
                                                        .w_full()
                                                        .h(px(10.))
                                                        .rounded_full()
                                                        .overflow_hidden()
                                                        .border_1()
                                                        .border_color(p.card_border)
                                                        // 底层浅色棋盘格，直观表现左侧透明到右侧实色渐变
                                                        .child(v_flex().size_full().children(
                                                            (0..2).map(|row| {
                                                                h_flex().flex_1().w_full().children(
                                                                    (0..24).map(move |col| {
                                                                        let light =
                                                                            (row + col) % 2 == 0;
                                                                        div().flex_1().h_full().bg(
                                                                            if light {
                                                                                srgb_hex(0xFFFFFF)
                                                                            } else {
                                                                                srgb_hex(0xD8DCE2)
                                                                            },
                                                                        )
                                                                    }),
                                                                )
                                                            }),
                                                        ))
                                                        // 上层当前色相从 0% 到 100% 透明度渐变带
                                                        .child(
                                                            h_flex().absolute().inset_0().children(
                                                                (0..24).map(|step| {
                                                                    let alpha =
                                                                        (step as f64) / 23.0;
                                                                    div().flex_1().h_full().bg(
                                                                        unit_rgb_to_hsla(
                                                                            current_key_rgb,
                                                                            alpha,
                                                                        ),
                                                                    )
                                                                }),
                                                            ),
                                                        ),
                                                )
                                                .child(render_gradient_track_thumb(
                                                    "vst-transparency-thumb",
                                                    transparency_ratio,
                                                    new_color,
                                                )),
                                        ),
                                ),
                        ),
                )
                // R / G / B / T 四格数值输入
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(render_channel_input("R", &view.vst_r_input, p))
                        .child(render_channel_input("G", &view.vst_g_input, p))
                        .child(render_channel_input("B", &view.vst_b_input, p))
                        .child(render_channel_input("T%", &view.vst_t_input, p)),
                )
                // 最多 10 个历史 + 预设色块行
                .child(
                    v_flex()
                        .w_full()
                        .gap_1p5()
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.text_secondary)
                                .child(tr(locale, TextKey::VstHistoryAndPresets)),
                        )
                        .child(h_flex().w_full().gap_1p5().flex_wrap().children(
                            swatches.into_iter().enumerate().map(|(ix, item)| {
                                let sw_color = unit_rgb_to_hsla(item.key_color, item.transparency);
                                let selected =
                                    (item.key_color[0] - session.draft.key_color[0]).abs() < 0.01
                                        && (item.key_color[1] - session.draft.key_color[1]).abs()
                                            < 0.01
                                        && (item.key_color[2] - session.draft.key_color[2]).abs()
                                            < 0.01;
                                div()
                                    .id(("vst-modal-swatch", ix))
                                    .size(px(24.))
                                    .rounded(px(6.))
                                    .bg(sw_color)
                                    .cursor_pointer()
                                    .when(selected, |d| d.border_2().border_color(p.switch_blue))
                                    .when(!selected, |d| d.border_1().border_color(p.card_border))
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.vst_picker_select_swatch(
                                            item.key_color,
                                            item.transparency,
                                            window,
                                            cx,
                                        );
                                    }))
                            }),
                        )),
                )
                // 容差与平滑双滑块
                .child(
                    v_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .w(px(72.))
                                        .text_xs()
                                        .text_color(p.text_secondary)
                                        .child(tr(locale, TextKey::VstTolerance)),
                                )
                                .child(
                                    div().flex_1().child(
                                        Slider::new(&view.vst_tolerance_slider)
                                            .flex_1()
                                            .bg(p.switch_blue)
                                            .accessibility_label(tr(
                                                locale,
                                                TextKey::VstToleranceA11y,
                                            )),
                                    ),
                                )
                                .child(
                                    div()
                                        .w(px(38.))
                                        .text_right()
                                        .text_xs()
                                        .font_features(tabular_nums_features())
                                        .text_color(p.text_primary)
                                        .child(format!("{tol_pct}%")),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .w(px(72.))
                                        .text_xs()
                                        .text_color(p.text_secondary)
                                        .child(tr(locale, TextKey::VstSmooth)),
                                )
                                .child(
                                    div().flex_1().child(
                                        Slider::new(&view.vst_smooth_slider)
                                            .flex_1()
                                            .bg(p.switch_blue)
                                            .accessibility_label(tr(
                                                locale,
                                                TextKey::VstSmoothA11y,
                                            )),
                                    ),
                                )
                                .child(
                                    div()
                                        .w(px(38.))
                                        .text_right()
                                        .text_xs()
                                        .font_features(tabular_nums_features())
                                        .text_color(p.text_primary)
                                        .child(format!("{smooth_pct}%")),
                                ),
                        ),
                )
                // 底部 取消 / 确认 胶囊按钮
                .child(
                    h_flex()
                        .mt_auto()
                        .w_full()
                        .gap_3()
                        .child(
                            native_secondary_button("btn-vst-picker-cancel", p)
                                .flex_1()
                                .h(px(40.))
                                .rounded_full()
                                .label(tr(locale, TextKey::BtnCancel))
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.cancel_vst_color_picker(window, cx);
                                })),
                        )
                        .child(
                            native_primary_button("btn-vst-picker-confirm", p)
                                .flex_1()
                                .h(px(40.))
                                .rounded_full()
                                .label(tr(locale, TextKey::BtnApplyConfirm))
                                .disabled(!view.service_status().allows_mutations())
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.confirm_vst_color_picker(window, cx);
                                })),
                        ),
                ),
        )
}

fn render_gradient_track_thumb(id: &'static str, ratio: f32, fill_color: Hsla) -> impl IntoElement {
    div()
        .id(id)
        .absolute()
        .top(px(2.))
        .left(relative(ratio.clamp(0.0, 1.0)))
        .ml(px(-8.))
        .size(px(16.))
        .rounded_full()
        .bg(srgb_hex(0xFFFFFF))
        .border_1()
        .border_color(gpui_kit::black().opacity(0.32))
        .shadow_sm()
        .child(
            div()
                .size_full()
                .rounded_full()
                .border_2()
                .border_color(srgb_hex(0xFFFFFF))
                .bg(fill_color),
        )
}

fn render_channel_input(
    label: &'static str,
    state: &Entity<gpui_kit::component::input::InputState>,
    p: NativePalette,
) -> impl IntoElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .child(
            div()
                .text_xs()
                .text_color(p.text_tertiary)
                .text_center()
                .child(label),
        )
        .child(Input::new(state).xsmall())
}
