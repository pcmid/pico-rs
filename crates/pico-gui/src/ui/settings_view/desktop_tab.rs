use gpui_kit::component::input::Input;
use gpui_kit::component::slider::Slider;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::*;
use pico_ipc::control::UiLocale;

use super::setting_title_block;
use crate::i18n::{TextKey, tr};
use crate::state::HostCapabilityGates;
use crate::ui::ControlPanelView;
use crate::ui::theme::{GroupedCardPos, NativePalette, grouped_card_row};

// =============================================================================
// 子 Tab 1：桌面显示（3 项独立圆角白卡，无重置按钮）
// =============================================================================

pub(super) fn render_desktop_display_tab(
    view: &ControlPanelView,
    online: bool,
    gates: &HostCapabilityGates,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let s = &view.settings.draft_streaming;
    let clipboard_disabled = !online || !gates.clipboard_sync.available;

    v_flex()
        .w_full()
        .gap_2p5()
        // 1. 文字锐化（0..100%，步进 1%，默认 0%）
        .child(
            grouped_card_row(GroupedCardPos::Single, p).child(
                v_flex()
                    .w_full()
                    .gap_2p5()
                    .child(setting_title_block(
                        tr(locale, TextKey::DesktopTextSharpenTitle),
                        Some(tr(locale, TextKey::DesktopTextSharpenSub)),
                        None,
                        locale,
                        p,
                    ))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_3()
                            .child(
                                div().flex_1().child(
                                    Slider::new(&view.desktop_sharpen_slider)
                                        .bg(p.switch_blue)
                                        .disabled(!online)
                                        .accessibility_label(tr(
                                            locale,
                                            TextKey::DesktopTextSharpenA11y,
                                        )),
                                ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div().w(px(64.)).child(
                                            Input::new(&view.desktop_sharpen_input)
                                                .xsmall()
                                                .disabled(!online),
                                        ),
                                    )
                                    .child(div().text_xs().text_color(p.text_secondary).child("%")),
                            ),
                    ),
            ),
        )
        // 2. 抗闪烁强度（-1.00..0.50，步进 0.01，推荐值 -0.25）
        .child(
            grouped_card_row(GroupedCardPos::Single, p).child(
                v_flex()
                    .w_full()
                    .gap_2p5()
                    .child(setting_title_block(
                        tr(locale, TextKey::DesktopAntiFlickerTitle),
                        Some(tr(locale, TextKey::DesktopAntiFlickerSub)),
                        None,
                        locale,
                        p,
                    ))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_3()
                            .child(
                                div().flex_1().child(
                                    Slider::new(&view.desktop_mipmap_slider)
                                        .bg(p.switch_blue)
                                        .disabled(!online)
                                        .accessibility_label(tr(
                                            locale,
                                            TextKey::DesktopAntiFlickerTitle,
                                        )),
                                ),
                            )
                            .child(
                                div().w(px(74.)).child(
                                    Input::new(&view.desktop_mipmap_input)
                                        .xsmall()
                                        .disabled(!online),
                                ),
                            ),
                    ),
            ),
        )
        // 3. 跨端剪贴板（按 Wayland 剪贴板能力动态置灰）
        .child(
            grouped_card_row(GroupedCardPos::Single, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(setting_title_block(
                        tr(locale, TextKey::DesktopClipboardTitle),
                        Some(tr(locale, TextKey::DesktopClipboardSub)),
                        gates.clipboard_sync.disabled_reason,
                        locale,
                        p,
                    ))
                    .child(
                        Switch::new("sw-desktop-clipboard")
                            .checked(s.desktop_clipboard)
                            .color(p.switch_blue)
                            .disabled(clipboard_disabled)
                            .accessibility_label(tr(locale, TextKey::DesktopClipboardTitle))
                            .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                let val = *checked;
                                view.mutate_streaming_immediate(
                                    move |st| st.desktop_clipboard = val,
                                    cx,
                                );
                            })),
                    ),
            ),
        )
}
