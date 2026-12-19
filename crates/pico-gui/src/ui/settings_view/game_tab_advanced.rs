use gpui_kit::component::input::Input;
use gpui_kit::component::slider::Slider;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::{FaceTrackingPreset, UiLocale};

use super::{
    DropdownOptionItem, SettingsDropdownSpec, setting_title_block, settings_dropdown_popover,
};
use crate::i18n::{self, TextKey, tr};
use crate::state::vst_inline_quick_swatches;
use crate::ui::ControlPanelView;
use crate::ui::theme::{GroupedCardPos, NativePalette, grouped_card_row};

pub(super) fn append_game_display_advanced_rows(
    card: Div,
    view: &ControlPanelView,
    online: bool,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> Div {
    let s = &view.settings.draft_streaming;
    let vst_enabled = s.vst_chroma_key.as_ref().is_some_and(|c| c.enabled);
    let vst_current_rgb = s
        .vst_chroma_key
        .as_ref()
        .map(|c| c.key_color)
        .unwrap_or([0.0, 1.0, 0.0]);
    let vst_current_alpha = s
        .vst_chroma_key
        .as_ref()
        .map(|c| c.transparency)
        .unwrap_or(1.0);
    let quick_swatches = vst_inline_quick_swatches(s.vst_chroma_key.as_ref());
    let view_entity = cx.entity().downgrade();

    card
        // 7. 图像锐化（0..100%，默认 75%）
        .child(
            grouped_card_row(GroupedCardPos::Middle, p).child(
                v_flex()
                    .w_full()
                    .gap_2()
                    .child(setting_title_block(
                        tr(locale, TextKey::GameImageSharpenTitle),
                        Some(tr(locale, TextKey::GameImageSharpenSub)),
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
                                    Slider::new(&view.game_sharpen_slider)
                                        .bg(p.switch_blue)
                                        .disabled(!online)
                                        .accessibility_label(tr(
                                            locale,
                                            TextKey::GameImageSharpenTitle,
                                        )),
                                ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div().w(px(64.)).child(
                                            Input::new(&view.game_sharpen_input)
                                                .xsmall()
                                                .disabled(!online),
                                        ),
                                    )
                                    .child(div().text_xs().text_color(p.text_secondary).child("%")),
                            ),
                    ),
            ),
        )
        // 8. 视频超分
        .child(
            grouped_card_row(GroupedCardPos::Middle, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(setting_title_block(
                        tr(locale, TextKey::GameVideoSuperResTitle),
                        Some(tr(locale, TextKey::GameVideoSuperResSub)),
                        None,
                        locale,
                        p,
                    ))
                    .child(
                        Switch::new("sw-game-super-res")
                            .checked(s.game_super_resolution)
                            .color(p.switch_blue)
                            .disabled(!online)
                            .accessibility_label(tr(locale, TextKey::GameVideoSuperResTitle))
                            .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                let val = *checked;
                                view.mutate_streaming_immediate(
                                    move |st| st.game_super_resolution = val,
                                    cx,
                                );
                            })),
                    ),
            ),
        )
        // 9. 伽马值（0.50..1.50，步进 0.01，默认 1.00）
        .child(
            grouped_card_row(GroupedCardPos::Middle, p).child(
                v_flex()
                    .w_full()
                    .gap_2()
                    .child(setting_title_block(
                        tr(locale, TextKey::GameGammaTitle),
                        None,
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
                                    Slider::new(&view.game_gamma_slider)
                                        .bg(p.switch_blue)
                                        .disabled(!online)
                                        .accessibility_label(tr(locale, TextKey::GameGammaTitle)),
                                ),
                            )
                            .child(
                                div().w(px(74.)).child(
                                    Input::new(&view.game_gamma_input)
                                        .xsmall()
                                        .disabled(!online),
                                ),
                            ),
                    ),
            ),
        )
        // 10. VST 环境透视模式（开启后展开 7 快捷色块 + 当前色块 + › 拾色器弹窗入口）
        .child(
            grouped_card_row(GroupedCardPos::Middle, p).child(
                v_flex()
                    .w_full()
                    .gap_3()
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(setting_title_block(
                                tr(locale, TextKey::GameVstTitle),
                                Some(tr(locale, TextKey::GameVstSub)),
                                None,
                                locale,
                                p,
                            ))
                            .child(
                                Switch::new("sw-game-vst-chroma")
                                    .checked(vst_enabled)
                                    .color(p.switch_blue)
                                    .disabled(!online)
                                    .accessibility_label(tr(locale, TextKey::GameVstTitle))
                                    .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                        let val = *checked;
                                        view.toggle_vst_chroma_enabled(val, cx);
                                    })),
                            ),
                    )
                    .when(vst_enabled, |col| {
                        let cur_swatch_bg = Hsla::from(Rgba {
                            r: vst_current_rgb[0] as f32,
                            g: vst_current_rgb[1] as f32,
                            b: vst_current_rgb[2] as f32,
                            a: vst_current_alpha.clamp(0.15, 1.0) as f32,
                        });
                        col.child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .pt_2()
                                .border_t_1()
                                .border_color(p.divider)
                                .child(h_flex().items_center().gap_2().children(
                                    quick_swatches.into_iter().enumerate().map(|(ix, item)| {
                                        let sw_bg = Hsla::from(Rgba {
                                            r: item.key_color[0] as f32,
                                            g: item.key_color[1] as f32,
                                            b: item.key_color[2] as f32,
                                            a: item.transparency.clamp(0.15, 1.0) as f32,
                                        });
                                        let is_cur = (item.key_color[0] - vst_current_rgb[0]).abs()
                                            < 0.01
                                            && (item.key_color[1] - vst_current_rgb[1]).abs()
                                                < 0.01
                                            && (item.key_color[2] - vst_current_rgb[2]).abs()
                                                < 0.01;
                                        div()
                                            .id(("vst-quick-swatch", ix))
                                            .size(px(24.))
                                            .rounded(px(6.))
                                            .bg(sw_bg)
                                            .when(online, |d| {
                                                d.cursor_pointer().on_click(cx.listener(
                                                    move |view, _, _, cx| {
                                                        view.select_vst_quick_swatch(
                                                            item.key_color,
                                                            item.transparency,
                                                            cx,
                                                        );
                                                    },
                                                ))
                                            })
                                            .when(is_cur, |d| {
                                                d.border_2().border_color(p.switch_blue)
                                            })
                                            .when(!is_cur, |d| {
                                                d.border_1().border_color(p.card_border)
                                            })
                                    }),
                                ))
                                .child(
                                    h_flex()
                                        .id("btn-open-vst-picker")
                                        .items_center()
                                        .gap_1p5()
                                        .px_2p5()
                                        .py_1()
                                        .rounded(px(8.))
                                        .bg(p.secondary_pill_bg)
                                        .when(online, |d| {
                                            d.cursor_pointer()
                                                .hover(|s| s.bg(p.secondary_pill_hover))
                                                .on_click(cx.listener(|view, _, window, cx| {
                                                    view.open_vst_color_picker(window, cx);
                                                }))
                                        })
                                        .child(
                                            div()
                                                .size(px(18.))
                                                .rounded(px(4.))
                                                .bg(cur_swatch_bg)
                                                .border_1()
                                                .border_color(p.card_border),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.text_primary)
                                                .child(tr(locale, TextKey::GameVstCustomLink)),
                                        ),
                                ),
                        )
                    }),
            ),
        )
        // 11. 表情模拟（4 档，混合驱动副标题如实注明语音口型待真机验证）
        .child(
            grouped_card_row(GroupedCardPos::Middle, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(setting_title_block(
                        tr(locale, TextKey::GameFaceTrackingTitle),
                        Some(tr(locale, TextKey::GameFaceTrackingSub)),
                        None,
                        locale,
                        p,
                    ))
                    .child(settings_dropdown_popover(
                        SettingsDropdownSpec {
                            popover_id: "popover-game-face-tracking",
                            trigger_id: "trigger-game-face-tracking",
                            scroll_id: Some("popover-game-face-tracking-scroll"),
                            opt_id_prefix: "opt-face-tracking",
                            menu_width: px(280.),
                            label_medium_weight: false,
                            trigger_label: i18n::face_tracking_label(locale, s.game_face_tracking)
                                .to_owned(),
                            trigger_disabled: !online,
                        },
                        [
                            FaceTrackingPreset::Off,
                            FaceTrackingPreset::FaceOnly,
                            FaceTrackingPreset::HybridFtLipsync,
                            FaceTrackingPreset::VrcftCompat,
                        ]
                        .into_iter()
                        .map(|preset| DropdownOptionItem {
                            value: preset,
                            label: i18n::face_tracking_label(locale, preset).into(),
                            subtitle: i18n::face_tracking_subtitle(locale, preset).map(Into::into),
                            selected: preset == s.game_face_tracking,
                            disabled: false,
                        })
                        .collect(),
                        view_entity.clone(),
                        p,
                        cx,
                        |this, preset, _, cx| {
                            this.mutate_streaming_immediate(
                                move |st| st.game_face_tracking = preset,
                                cx,
                            );
                        },
                    )),
            ),
        )
        // 12. 手柄灵敏度（0..100%，默认 50%）
        .child(
            grouped_card_row(GroupedCardPos::Middle, p).child(
                v_flex()
                    .w_full()
                    .gap_2()
                    .child(setting_title_block(
                        tr(locale, TextKey::GameControllerSensTitle),
                        Some(tr(locale, TextKey::GameControllerSensSub)),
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
                                    Slider::new(&view.game_sensitivity_slider)
                                        .bg(p.switch_blue)
                                        .disabled(!online)
                                        .accessibility_label(tr(
                                            locale,
                                            TextKey::GameControllerSensTitle,
                                        )),
                                ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div().w(px(64.)).child(
                                            Input::new(&view.game_sensitivity_input)
                                                .xsmall()
                                                .disabled(!online),
                                        ),
                                    )
                                    .child(div().text_xs().text_color(p.text_secondary).child("%")),
                            ),
                    ),
            ),
        )
        // 13. 手势追踪
        .child(
            grouped_card_row(GroupedCardPos::Last, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(setting_title_block(
                        tr(locale, TextKey::GameHandTrackingTitle),
                        Some(tr(locale, TextKey::GameHandTrackingSub)),
                        None,
                        locale,
                        p,
                    ))
                    .child(
                        Switch::new("sw-game-hand-tracking")
                            .checked(s.game_hand_tracking)
                            .color(p.switch_blue)
                            .disabled(!online)
                            .accessibility_label(tr(locale, TextKey::GameHandTrackingTitle))
                            .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                let val = *checked;
                                view.mutate_streaming_immediate(
                                    move |st| st.game_hand_tracking = val,
                                    cx,
                                );
                            })),
                    ),
            ),
        )
}
