use gpui_kit::component::input::Input;
use gpui_kit::component::slider::Slider;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::{
    ColorMode, MAX_VR_BITRATE_AVC_HIGH_MBPS, MAX_VR_BITRATE_STANDARD_MBPS, MIN_VR_BITRATE_MBPS,
    UiLocale, VrCodecPreference, VrResolutionPreset,
};

use super::game_tab_advanced::append_game_display_advanced_rows;
use super::{
    DropdownOptionItem, SettingsDropdownSpec, setting_title_block, settings_dropdown_popover,
};
use crate::i18n::{self, TextKey, tr};
use crate::state::{UiModalState, is_vr_codec_supported, vr_codec_disabled_reason_for_locale};
use crate::ui::ControlPanelView;
use crate::ui::theme::{
    GroupedCardPos, NativePalette, grouped_card_row, native_secondary_button, tabular_nums_features,
};

// =============================================================================
// 子 Tab 2：游戏显示（顶部提示栏 + 2 分组卡共 13 项 + 底部居中重置按钮）
// =============================================================================

pub(super) fn render_game_display_tab(
    view: &ControlPanelView,
    online: bool,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let s = &view.settings.draft_streaming;
    let caps = &view.snapshot.state.host_capabilities;
    let cur_res = s.game_resolution;
    let cur_codec = s.game_codec;
    let max_bitrate = s.max_active_game_bitrate_mbps();
    let rec_bitrate = cur_res.default_bitrate_mbps();
    let is_game_default = view.settings.is_game_display_default();
    let view_entity = cx.entity().downgrade();

    v_flex()
        .w_full()
        .gap_3()
        // 顶部提示栏
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .px_1()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_secondary)
                        .child(tr(locale, TextKey::SteamVrRestartNotice)),
                ),
        )
        // 第 1 分组卡：清晰度 + 码率（上下拼接圆角 8px，行距 2px）
        .child(
            v_flex()
                .w_full()
                .gap(px(2.))
                // 1. 清晰度（8 档带显卡推荐副标题的 280px 下拉菜单）
                .child(
                    grouped_card_row(GroupedCardPos::First, p).child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(setting_title_block(
                                tr(locale, TextKey::GameResolutionTitle),
                                Some(tr(locale, TextKey::GameResolutionSub)),
                                None,
                                locale,
                                p,
                            ))
                            .child(settings_dropdown_popover(
                                SettingsDropdownSpec {
                                    popover_id: "popover-game-resolution",
                                    trigger_id: "trigger-game-resolution",
                                    scroll_id: Some("popover-game-res-scroll"),
                                    opt_id_prefix: "opt-res",
                                    menu_width: px(280.),
                                    label_medium_weight: true,
                                    trigger_label: format!(
                                        "{} ({})",
                                        i18n::vr_resolution_label(locale, cur_res),
                                        cur_res.eye_pixels()
                                    ),
                                    trigger_disabled: !online,
                                },
                                VrResolutionPreset::ALL
                                    .into_iter()
                                    .map(|preset| DropdownOptionItem {
                                        value: preset,
                                        label: format!(
                                            "{}  {}×{}",
                                            i18n::vr_resolution_label(locale, preset),
                                            preset.eye_pixels(),
                                            preset.eye_pixels()
                                        )
                                        .into(),
                                        subtitle: Some(
                                            i18n::vr_resolution_gpu_subtitle(locale, preset).into(),
                                        ),
                                        selected: preset == cur_res,
                                        disabled: false,
                                    })
                                    .collect(),
                                view_entity.clone(),
                                p,
                                cx,
                                |this, preset, window, cx| {
                                    this.request_select_game_resolution(preset, window, cx);
                                },
                            )),
                    ),
                )
                // 2. 码率（按清晰度档位独立记忆 + 滑块 + 数值输入 + 推荐刻度与 600M 刻度）
                .child(
                    grouped_card_row(GroupedCardPos::Last, p).child(
                        v_flex()
                            .w_full()
                            .gap_2()
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(15.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child(tr(locale, TextKey::GameBitrateTitle)),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_right()
                                            .text_size(px(11.))
                                            .font_features(tabular_nums_features())
                                            .text_color(p.text_tertiary)
                                            .child(i18n::format_bitrate_subtitle(
                                                locale,
                                                MIN_VR_BITRATE_MBPS,
                                                max_bitrate,
                                                rec_bitrate,
                                                max_bitrate == MAX_VR_BITRATE_AVC_HIGH_MBPS,
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .gap_1()
                                            .child(
                                                Slider::new(&view.game_bitrate_slider)
                                                    .bg(p.switch_blue)
                                                    .disabled(!online)
                                                    .accessibility_label(tr(
                                                        locale,
                                                        TextKey::GameBitrateA11y,
                                                    )),
                                            )
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .justify_between()
                                                    .text_size(px(10.))
                                                    .font_features(tabular_nums_features())
                                                    .text_color(p.text_tertiary)
                                                    .child(format!("{MIN_VR_BITRATE_MBPS}M"))
                                                    .child(i18n::format_bitrate_recommended_chip(
                                                        locale,
                                                        rec_bitrate,
                                                    ))
                                                    .when(
                                                        max_bitrate == MAX_VR_BITRATE_AVC_HIGH_MBPS,
                                                        |row| {
                                                            row.child(format!(
                                                                "{MAX_VR_BITRATE_STANDARD_MBPS}M"
                                                            ))
                                                        },
                                                    )
                                                    .child(format!("{max_bitrate}M")),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                div().w(px(68.)).child(
                                                    Input::new(&view.game_bitrate_input)
                                                        .xsmall()
                                                        .disabled(!online),
                                                ),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.text_secondary)
                                                    .child("Mbps"),
                                            ),
                                    ),
                            ),
                    ),
                ),
        )
        // 第 2 分组卡：11 项（上下拼接圆角 8px，行距 2px）
        .child(append_game_display_advanced_rows(
            v_flex()
                .w_full()
                .gap(px(2.))
                // 3. 编码方式（按 HostCapabilities.supported_codecs 动态置灰不支持项）
                .child(
                    grouped_card_row(GroupedCardPos::First, p).child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(setting_title_block(
                                tr(locale, TextKey::GameCodecTitle),
                                Some(tr(locale, TextKey::GameCodecSub)),
                                None,
                                locale,
                                p,
                            ))
                            .child(settings_dropdown_popover(
                                SettingsDropdownSpec {
                                    popover_id: "popover-game-codec",
                                    trigger_id: "trigger-game-codec",
                                    scroll_id: None,
                                    opt_id_prefix: "opt-codec",
                                    menu_width: px(260.),
                                    label_medium_weight: true,
                                    trigger_label: cur_codec.label().to_owned(),
                                    trigger_disabled: !online,
                                },
                                VrCodecPreference::ALL
                                    .into_iter()
                                    .map(|codec| {
                                        let supported = is_vr_codec_supported(caps, codec);
                                        DropdownOptionItem {
                                            value: codec,
                                            label: codec.label().into(),
                                            subtitle: vr_codec_disabled_reason_for_locale(
                                                caps, codec, locale,
                                            )
                                            .map(Into::into),
                                            selected: codec == cur_codec,
                                            disabled: !supported,
                                        }
                                    })
                                    .collect(),
                                view_entity.clone(),
                                p,
                                cx,
                                |this, codec, window, cx| {
                                    this.select_game_codec(codec, window, cx);
                                },
                            )),
                    ),
                )
                // 4. 插帧
                .child(
                    grouped_card_row(GroupedCardPos::Middle, p).child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(setting_title_block(
                                tr(locale, TextKey::GameMotionSmoothTitle),
                                Some(tr(locale, TextKey::GameMotionSmoothSub)),
                                None,
                                locale,
                                p,
                            ))
                            .child(
                                Switch::new("sw-game-asw")
                                    .checked(s.game_asw)
                                    .color(p.switch_blue)
                                    .disabled(!online)
                                    .accessibility_label(tr(locale, TextKey::GameMotionSmoothTitle))
                                    .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                        let val = *checked;
                                        view.mutate_streaming_immediate(
                                            move |st| st.game_asw = val,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
                )
                // 5. 色彩增强（选「关闭」联动伽马 1.11）
                .child(
                    grouped_card_row(GroupedCardPos::Middle, p).child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(setting_title_block(
                                tr(locale, TextKey::GameColorEnhanceTitle),
                                Some(tr(locale, TextKey::GameColorEnhanceSub)),
                                None,
                                locale,
                                p,
                            ))
                            .child(settings_dropdown_popover(
                                SettingsDropdownSpec {
                                    popover_id: "popover-game-color-mode",
                                    trigger_id: "trigger-game-color-mode",
                                    scroll_id: None,
                                    opt_id_prefix: "opt-color-mode",
                                    menu_width: px(180.),
                                    label_medium_weight: false,
                                    trigger_label: i18n::color_mode_label(
                                        locale,
                                        s.game_color_mode,
                                    )
                                    .to_owned(),
                                    trigger_disabled: !online,
                                },
                                [
                                    ColorMode::None,
                                    ColorMode::Default,
                                    ColorMode::Rec2020,
                                    ColorMode::Hsv14,
                                ]
                                .into_iter()
                                .map(|mode| DropdownOptionItem {
                                    value: mode,
                                    label: i18n::color_mode_label(locale, mode).into(),
                                    subtitle: None,
                                    selected: mode == s.game_color_mode,
                                    disabled: false,
                                })
                                .collect(),
                                view_entity.clone(),
                                p,
                                cx,
                                |this, mode, window, cx| {
                                    this.select_game_color_mode(mode, window, cx);
                                },
                            )),
                    ),
                )
                // 6. 帧缓冲
                .child(
                    grouped_card_row(GroupedCardPos::Middle, p).child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(setting_title_block(
                                tr(locale, TextKey::GameFrameBufferTitle),
                                Some(tr(locale, TextKey::GameFrameBufferSub)),
                                None,
                                locale,
                                p,
                            ))
                            .child(
                                Switch::new("sw-game-frame-buffer")
                                    .checked(s.game_frame_buffer)
                                    .color(p.switch_blue)
                                    .disabled(!online)
                                    .accessibility_label(tr(locale, TextKey::GameFrameBufferTitle))
                                    .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                        let val = *checked;
                                        view.mutate_streaming_immediate(
                                            move |st| st.game_frame_buffer = val,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
                ),
            view,
            online,
            locale,
            p,
            cx,
        ))
        // 底部居中「重置设置」胶囊（全默认或离线时由 NativeButton 自身单层 disabled 态弱化）
        .child(
            div().w_full().flex().justify_center().pt_2().child(
                native_secondary_button("btn-reset-game-settings", p)
                    .h(px(48.))
                    .px_8()
                    .rounded_full()
                    .label(tr(locale, TextKey::BtnResetSettings))
                    .disabled(!online || is_game_default)
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.open_modal(UiModalState::ResetGameSettingsConfirm, cx);
                    })),
            ),
        )
}
