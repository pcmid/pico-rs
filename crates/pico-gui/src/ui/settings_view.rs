use gpui_kit::component::input::Input;
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::Slider;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::{
    AudioOutputMode, ColorMode, FaceTrackingPreset, MAX_VR_BITRATE_AVC_HIGH_MBPS,
    MAX_VR_BITRATE_STANDARD_MBPS, MIN_VR_BITRATE_MBPS, OpenXrRuntimeChoice, UiLanguagePreference,
    UiLocale, VrCodecPreference, VrResolutionPreset,
};

use crate::i18n::{self, TextKey, tr};
use crate::state::{
    HostCapabilityGates, SettingsSubTab, UiModalState, is_vr_codec_supported,
    vr_codec_disabled_reason_for_locale, vst_inline_quick_swatches,
};
use crate::ui::ControlPanelView;
use crate::ui::theme::{
    GroupedCardPos, NativeButton, NativePalette, StatusTone, grouped_card_row,
    native_secondary_button, status_notice, tabular_nums_features,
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

// =============================================================================
// 子 Tab 1：桌面显示（3 项独立圆角白卡，无重置按钮）
// =============================================================================

fn render_desktop_display_tab(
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

// =============================================================================
// 子 Tab 2：游戏显示（顶部提示栏 + 2 分组卡共 13 项 + 底部居中重置按钮）
// =============================================================================

fn render_game_display_tab(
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
        .child(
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
                )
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
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.text_secondary)
                                                    .child("%"),
                                            ),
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
                                    .accessibility_label(tr(
                                        locale,
                                        TextKey::GameVideoSuperResTitle,
                                    ))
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
                                                .accessibility_label(tr(
                                                    locale,
                                                    TextKey::GameGammaTitle,
                                                )),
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
                                            .on_change(cx.listener(
                                                |view, checked: &bool, _, cx| {
                                                    let val = *checked;
                                                    view.toggle_vst_chroma_enabled(val, cx);
                                                },
                                            )),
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
                                            quick_swatches.into_iter().enumerate().map(
                                                |(ix, item)| {
                                                    let sw_bg = Hsla::from(Rgba {
                                                        r: item.key_color[0] as f32,
                                                        g: item.key_color[1] as f32,
                                                        b: item.key_color[2] as f32,
                                                        a: item.transparency.clamp(0.15, 1.0)
                                                            as f32,
                                                    });
                                                    let is_cur = (item.key_color[0]
                                                        - vst_current_rgb[0])
                                                        .abs()
                                                        < 0.01
                                                        && (item.key_color[1] - vst_current_rgb[1])
                                                            .abs()
                                                            < 0.01
                                                        && (item.key_color[2] - vst_current_rgb[2])
                                                            .abs()
                                                            < 0.01;
                                                    div()
                                                        .id(("vst-quick-swatch", ix))
                                                        .size(px(24.))
                                                        .rounded(px(6.))
                                                        .bg(sw_bg)
                                                        .when(online, |d| {
                                                            d.cursor_pointer()
                                                                .on_click(cx.listener(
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
                                                },
                                            ),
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
                                                        .on_click(cx.listener(
                                                            |view, _, window, cx| {
                                                                view.open_vst_color_picker(
                                                                    window, cx,
                                                                );
                                                            },
                                                        ))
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
                                                        .child(tr(
                                                            locale,
                                                            TextKey::GameVstCustomLink,
                                                        )),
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
                                    trigger_label: i18n::face_tracking_label(
                                        locale,
                                        s.game_face_tracking,
                                    )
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
                                    subtitle: i18n::face_tracking_subtitle(locale, preset)
                                        .map(Into::into),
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
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.text_secondary)
                                                    .child("%"),
                                            ),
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
                ),
        )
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

// =============================================================================
// 子 Tab 3：音频（5 项拼接分组卡 + 底部居中「重置音频设置」胶囊）
// =============================================================================

fn render_audio_tab(
    view: &ControlPanelView,
    online: bool,
    gates: &HostCapabilityGates,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let s = &view.settings.draft_streaming;
    let pipewire_ok = gates.audio_pipeline.available;
    let audio_disabled = !online || !pipewire_ok;
    let mic_vol_disabled = audio_disabled || !s.audio_mic_enabled;
    let is_audio_default = view.settings.is_audio_default();
    let view_entity = cx.entity().downgrade();
    let mic_vol_hint = if !s.audio_mic_enabled {
        tr(locale, TextKey::AudioMicVolumeMutedHint)
    } else {
        tr(locale, TextKey::AudioMicVolumeGainHint)
    };

    v_flex()
        .w_full()
        .gap_3()
        .child(
            v_flex()
                .w_full()
                .gap(px(2.))
                // 1. 一体机麦克风（开关 A 类 + 内联音量增益滑块 0..=100，默认 50 = 1.0x）
                .child(
                    grouped_card_row(GroupedCardPos::First, p).child(
                        v_flex()
                            .w_full()
                            .gap_2p5()
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .child(setting_title_block(
                                        tr(locale, TextKey::AudioMicTitle),
                                        Some(tr(locale, TextKey::AudioMicSub)),
                                        gates.audio_pipeline.disabled_reason,
                                        locale,
                                        p,
                                    ))
                                    .child(
                                        Switch::new("sw-audio-mic")
                                            .checked(s.audio_mic_enabled)
                                            .color(p.switch_blue)
                                            .disabled(audio_disabled)
                                            .accessibility_label(tr(locale, TextKey::AudioMicTitle))
                                            .on_change(cx.listener(
                                                |view, checked: &bool, _, cx| {
                                                    let val = *checked;
                                                    view.mutate_streaming_immediate(
                                                        move |st| st.audio_mic_enabled = val,
                                                        cx,
                                                    );
                                                },
                                            )),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .w_full()
                                    .gap_1()
                                    .when(mic_vol_disabled, |d| d.opacity(0.5))
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .gap_3()
                                            .child(
                                                div().text_xs().text_color(p.text_secondary).child(
                                                    tr(locale, TextKey::AudioMicVolumeLabel),
                                                ),
                                            )
                                            .child(
                                                div().flex_1().child(
                                                    Slider::new(&view.audio_mic_vol_slider)
                                                        .bg(p.switch_blue)
                                                        .disabled(mic_vol_disabled)
                                                        .accessibility_label(tr(
                                                            locale,
                                                            TextKey::AudioMicVolumeA11y,
                                                        )),
                                                ),
                                            )
                                            .child(
                                                div()
                                                    .w(px(40.))
                                                    .text_right()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .font_features(tabular_nums_features())
                                                    .text_color(if mic_vol_disabled {
                                                        p.text_tertiary
                                                    } else {
                                                        p.text_primary
                                                    })
                                                    .child(format!("{}%", s.audio_mic_volume_pct)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(p.text_tertiary)
                                            .child(mic_vol_hint),
                                    ),
                            ),
                    ),
                )
                // 2. 一体机麦克风降噪（暂未接入后台软件降噪，保持诚实置灰）
                .child(
                    grouped_card_row(GroupedCardPos::Middle, p).child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .opacity(0.6)
                            .child(setting_title_block(
                                tr(locale, TextKey::AudioMicDenoiseTitle),
                                Some(tr(locale, TextKey::AudioMicDenoiseDisabledSub)),
                                None,
                                locale,
                                p,
                            ))
                            .child(
                                Switch::new("sw-audio-mic-denoise")
                                    .checked(false)
                                    .color(p.switch_blue)
                                    .disabled(true)
                                    .accessibility_label(tr(locale, TextKey::AudioMicDenoiseTitle)),
                            ),
                    ),
                )
                // 3. 串流连接后自动切换至一体机麦克风（暂未自动改默认声卡，保持诚实置灰）
                .child(
                    grouped_card_row(GroupedCardPos::Middle, p).child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .opacity(0.6)
                            .child(setting_title_block(
                                tr(locale, TextKey::AudioAutoSwitchMicTitle),
                                Some(tr(locale, TextKey::AudioAutoSwitchMicDisabledSub)),
                                None,
                                locale,
                                p,
                            ))
                            .child(
                                Switch::new("sw-audio-auto-mic")
                                    .checked(false)
                                    .color(p.switch_blue)
                                    .disabled(true)
                                    .accessibility_label(tr(
                                        locale,
                                        TextKey::AudioAutoSwitchMicTitle,
                                    )),
                            ),
                    ),
                )
                // 4. 桌面串流 Head-locked 空间音频（A 类）
                .child(
                    grouped_card_row(GroupedCardPos::Middle, p).child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(setting_title_block(
                                tr(locale, TextKey::AudioDesktopSpatialTitle),
                                Some(tr(locale, TextKey::AudioDesktopSpatialSub)),
                                gates.audio_pipeline.disabled_reason,
                                locale,
                                p,
                            ))
                            .child(
                                Switch::new("sw-audio-spatial")
                                    .checked(s.audio_desktop_spatial_enabled)
                                    .color(p.switch_blue)
                                    .disabled(audio_disabled)
                                    .accessibility_label(tr(
                                        locale,
                                        TextKey::AudioDesktopSpatialTitle,
                                    ))
                                    .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                        let val = *checked;
                                        view.mutate_streaming_immediate(
                                            move |st| st.audio_desktop_spatial_enabled = val,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
                )
                // 5. 声音输出（A 类 3 档，默认「头戴和电脑同时发声」）
                .child(
                    grouped_card_row(GroupedCardPos::Last, p).child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(setting_title_block(
                                tr(locale, TextKey::AudioOutputTitle),
                                None,
                                gates.audio_pipeline.disabled_reason,
                                locale,
                                p,
                            ))
                            .child(settings_dropdown_popover(
                                SettingsDropdownSpec {
                                    popover_id: "popover-audio-output",
                                    trigger_id: "trigger-audio-output",
                                    scroll_id: None,
                                    opt_id_prefix: "opt-audio-out",
                                    menu_width: px(210.),
                                    label_medium_weight: false,
                                    trigger_label: i18n::audio_output_label(locale, s.audio_output)
                                        .to_owned(),
                                    trigger_disabled: audio_disabled,
                                },
                                [
                                    AudioOutputMode::Hmd,
                                    AudioOutputMode::Pc,
                                    AudioOutputMode::Both,
                                ]
                                .into_iter()
                                .map(|mode| DropdownOptionItem {
                                    value: mode,
                                    label: i18n::audio_output_label(locale, mode).into(),
                                    subtitle: None,
                                    selected: mode == s.audio_output,
                                    disabled: false,
                                })
                                .collect(),
                                view_entity.clone(),
                                p,
                                cx,
                                |this, mode, _, cx| {
                                    this.mutate_streaming_immediate(
                                        move |st| st.audio_output = mode,
                                        cx,
                                    );
                                },
                            )),
                    ),
                ),
        )
        // 底部居中「重置音频设置」胶囊（全默认或音频不可用时由 NativeButton 自身单层 disabled 态弱化）
        .child(
            div().w_full().flex().justify_center().pt_2().child(
                native_secondary_button("btn-reset-audio-settings", p)
                    .h(px(48.))
                    .px_8()
                    .rounded_full()
                    .label(tr(locale, TextKey::BtnResetAudioSettings))
                    .disabled(audio_disabled || is_audio_default)
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.open_modal(UiModalState::ResetAudioSettingsConfirm, cx);
                    })),
            ),
        )
}

// =============================================================================
// 子 Tab 4：通用（7 项拼接分组卡，无重置按钮）
// =============================================================================

fn render_general_tab(
    view: &ControlPanelView,
    online: bool,
    gates: &HostCapabilityGates,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let s = &view.settings.draft_streaming;
    let pol = &view.settings.draft_policy;
    let km_disabled = !online || !gates.host_input_capture.available;
    let close_to_tray = view.gui_prefs.close_to_tray_enabled();
    let cur_lang_pref = view.current_language_pref();
    let view_entity = cx.entity().downgrade();

    v_flex()
        .w_full()
        .gap(px(2.))
        // 1. 自动码率（原生位于通用首项，绑定 game_auto_bitrate）
        .child(
            grouped_card_row(GroupedCardPos::First, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(setting_title_block(
                        tr(locale, TextKey::GeneralAutoBitrateTitle),
                        Some(tr(locale, TextKey::GeneralAutoBitrateSub)),
                        None,
                        locale,
                        p,
                    ))
                    .child(
                        Switch::new("sw-general-auto-bitrate")
                            .checked(s.game_auto_bitrate)
                            .color(p.switch_blue)
                            .disabled(!online)
                            .accessibility_label(tr(locale, TextKey::GeneralAutoBitrateTitle))
                            .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                let val = *checked;
                                view.mutate_streaming_immediate(
                                    move |st| st.game_auto_bitrate = val,
                                    cx,
                                );
                            })),
                    ),
            ),
        )
        // 2. 无线连接时电脑端确认
        .child(
            grouped_card_row(GroupedCardPos::Middle, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(setting_title_block(
                        tr(locale, TextKey::GeneralConfirmWirelessTitle),
                        Some(tr(locale, TextKey::GeneralConfirmWirelessSub)),
                        None,
                        locale,
                        p,
                    ))
                    .child(
                        Switch::new("sw-general-wireless-confirm")
                            .checked(pol.confirm_wireless_connect)
                            .color(p.switch_blue)
                            .disabled(!online)
                            .accessibility_label(tr(locale, TextKey::GeneralConfirmWirelessTitle))
                            .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                let val = *checked;
                                view.mutate_policy_immediate(
                                    move |policy| policy.confirm_wireless_connect = val,
                                    cx,
                                );
                            })),
                    ),
            ),
        )
        // 3. 自动接入键鼠反控（Windows 快捷键文案 + 合成器能力置灰）
        .child(
            grouped_card_row(GroupedCardPos::Middle, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(setting_title_block(
                        tr(locale, TextKey::GeneralAutoKmTitle),
                        Some(tr(locale, TextKey::GeneralAutoKmSub)),
                        gates.host_input_capture.disabled_reason,
                        locale,
                        p,
                    ))
                    .child(
                        Switch::new("sw-general-auto-km")
                            .checked(pol.auto_km_reverse_control)
                            .color(p.switch_blue)
                            .disabled(km_disabled)
                            .accessibility_label(tr(locale, TextKey::GeneralAutoKmTitle))
                            .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                let val = *checked;
                                view.mutate_policy_immediate(
                                    move |policy| policy.auto_km_reverse_control = val,
                                    cx,
                                );
                            })),
                    ),
            ),
        )
        // 4. 开机自动运行（C 类置灰，严禁写 systemd 单元）
        .child(
            grouped_card_row(GroupedCardPos::Middle, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .opacity(0.6)
                    .child(setting_title_block(
                        tr(locale, TextKey::GeneralAutostartTitle),
                        Some(tr(locale, TextKey::GeneralAutostartSub)),
                        None,
                        locale,
                        p,
                    ))
                    .child(
                        Switch::new("sw-general-autostart")
                            .checked(false)
                            .color(p.switch_blue)
                            .disabled(true)
                            .accessibility_label(tr(locale, TextKey::GeneralAutostartTitle)),
                    ),
            ),
        )
        // 5. 关闭应用时最小化到托盘（本地 gui.json 持久化）
        .child(
            grouped_card_row(GroupedCardPos::Middle, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(setting_title_block(
                        tr(locale, TextKey::GeneralCloseToTrayTitle),
                        Some(tr(locale, TextKey::GeneralCloseToTraySub)),
                        None,
                        locale,
                        p,
                    ))
                    .child(
                        Switch::new("sw-general-close-tray")
                            .checked(close_to_tray)
                            .color(p.switch_blue)
                            .accessibility_label(tr(locale, TextKey::GeneralCloseToTrayTitle))
                            .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                view.set_close_to_tray_pref(*checked, cx);
                            })),
                    ),
            ),
        )
        // 6. 语言（实时切换：跟随系统 / 简体中文 / English，唯一通过后台 DaemonStateView.ui_language 持久化并同步托盘菜单）
        .child(
            grouped_card_row(GroupedCardPos::Middle, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(setting_title_block(
                        tr(locale, TextKey::GeneralLanguageTitle),
                        Some(tr(locale, TextKey::GeneralLanguageSub)),
                        None,
                        locale,
                        p,
                    ))
                    .child(settings_dropdown_popover(
                        SettingsDropdownSpec {
                            popover_id: "popover-general-language",
                            trigger_id: "trigger-general-lang",
                            scroll_id: None,
                            opt_id_prefix: "opt-general-lang",
                            menu_width: px(190.),
                            label_medium_weight: false,
                            trigger_label: i18n::language_pref_label(locale, cur_lang_pref)
                                .to_owned(),
                            trigger_disabled: false,
                        },
                        UiLanguagePreference::ALL
                            .into_iter()
                            .map(|pref| DropdownOptionItem {
                                value: pref,
                                label: i18n::language_pref_label(locale, pref).into(),
                                subtitle: None,
                                selected: pref == cur_lang_pref,
                                disabled: false,
                            })
                            .collect(),
                        view_entity.clone(),
                        p,
                        cx,
                        |this, pref, window, cx| {
                            this.set_ui_language_pref(pref, window, cx);
                        },
                    )),
            ),
        )
        // 7. 软件版本（只读展示 V + CARGO_PKG_VERSION）
        .child(
            grouped_card_row(GroupedCardPos::Last, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(setting_title_block(
                        tr(locale, TextKey::GeneralSoftwareVersionTitle),
                        None,
                        None,
                        locale,
                        p,
                    ))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .font_features(tabular_nums_features())
                            .text_color(p.text_secondary)
                            .child(format!("V{}", env!("CARGO_PKG_VERSION"))),
                    ),
            ),
        )
}

// =============================================================================
// 子 Tab 5：实验室（3 组独立卡片，无重置按钮）
// =============================================================================

fn render_lab_tab(
    view: &ControlPanelView,
    online: bool,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let s = &view.settings.draft_streaming;
    let drm_count = view
        .snapshot
        .state
        .host_capabilities
        .direct_display
        .leasable_connector_count;
    let view_entity = cx.entity().downgrade();
    let dp_pcvr_sub = i18n::format_lab_dp_pcvr_sub(locale, drm_count);

    v_flex()
        .w_full()
        .gap_2p5()
        // 1. DP-PCVR 模式（C 类置灰折叠行）
        .child(
            grouped_card_row(GroupedCardPos::Single, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .opacity(0.6)
                    .child(setting_title_block(
                        tr(locale, TextKey::LabDpPcvrTitle),
                        Some(&dp_pcvr_sub),
                        None,
                        locale,
                        p,
                    ))
                    .child(
                        Switch::new("sw-lab-dp-pcvr")
                            .checked(false)
                            .color(p.switch_blue)
                            .disabled(true)
                            .accessibility_label(tr(locale, TextKey::LabDpPcvrTitle)),
                    ),
            ),
        )
        // 2. OpenXR 运行时（SteamVR / PICO XR，失败自动回滚并弹窗）
        .child(
            grouped_card_row(GroupedCardPos::Single, p).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(setting_title_block(
                        tr(locale, TextKey::LabOpenXrRuntimeTitle),
                        Some(tr(locale, TextKey::LabOpenXrRuntimeSub)),
                        None,
                        locale,
                        p,
                    ))
                    .child({
                        let disabled = !online || view.runtime_switch_in_flight;
                        let oxr = &view.snapshot.state.openxr_runtime;
                        let trigger_label = if view.runtime_switch_in_flight {
                            tr(locale, TextKey::SwitchingEllipsis).to_owned()
                        } else {
                            i18n::format_openxr_dropdown_trigger_label(locale, online, oxr)
                                .to_owned()
                        };
                        settings_dropdown_popover(
                            SettingsDropdownSpec {
                                popover_id: "popover-lab-openxr",
                                trigger_id: "trigger-lab-openxr",
                                scroll_id: None,
                                opt_id_prefix: "opt-lab-oxr",
                                menu_width: px(332.),
                                label_medium_weight: true,
                                trigger_label,
                                trigger_disabled: disabled,
                            },
                            [OpenXrRuntimeChoice::SteamXr, OpenXrRuntimeChoice::OpenXr]
                                .into_iter()
                                .map(|choice| {
                                    let item_disabled = oxr.is_choice_disabled(choice);
                                    DropdownOptionItem {
                                        value: choice,
                                        label: i18n::runtime_choice_label(locale, choice).into(),
                                        subtitle: item_disabled.then(|| {
                                            tr(locale, TextKey::OpenXrSteamVrNotDetected).into()
                                        }),
                                        selected: oxr.is_choice_selected(online, choice),
                                        disabled: item_disabled,
                                    }
                                })
                                .collect(),
                            view_entity.clone(),
                            p,
                            cx,
                            |this, choice, _, cx| {
                                this.request_switch_openxr_runtime_choice(choice, cx);
                            },
                        )
                    }),
            ),
        )
        // 3. PICOXR 开发者模式（关->开弹风险确认窗，开启后同卡展开 Alpha 与 Depth 子开关）
        .child(
            grouped_card_row(GroupedCardPos::Single, p).child(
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
                                tr(locale, TextKey::LabDevModeTitle),
                                Some(tr(locale, TextKey::LabDevModeSub)),
                                None,
                                locale,
                                p,
                            ))
                            .child(
                                Switch::new("sw-lab-developer-mode")
                                    .checked(s.developer_mode)
                                    .color(p.switch_blue)
                                    .disabled(!online)
                                    .accessibility_label(tr(locale, TextKey::LabDevModeTitle))
                                    .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                        view.request_toggle_developer_mode(*checked, cx);
                                    })),
                            ),
                    )
                    .when(s.developer_mode, |card| {
                        card.child(div().w_full().h(px(1.)).bg(p.divider))
                            .child(
                                h_flex()
                                    .w_full()
                                    .h(px(48.))
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(p.text_primary)
                                            .child(tr(locale, TextKey::LabAlphaChannel)),
                                    )
                                    .child(
                                        Switch::new("sw-lab-alpha-ext")
                                            .checked(s.alpha_enabled)
                                            .color(p.switch_blue)
                                            .disabled(!online)
                                            .accessibility_label(tr(
                                                locale,
                                                TextKey::LabAlphaChannel,
                                            ))
                                            .on_change(cx.listener(
                                                |view, checked: &bool, _, cx| {
                                                    let val = *checked;
                                                    view.mutate_streaming_immediate(
                                                        move |st| st.alpha_enabled = val,
                                                        cx,
                                                    );
                                                },
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .h(px(48.))
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(p.text_primary)
                                            .child(tr(locale, TextKey::LabDepthChannel)),
                                    )
                                    .child(
                                        Switch::new("sw-lab-depth-ext")
                                            .checked(s.depth_enabled)
                                            .color(p.switch_blue)
                                            .disabled(!online)
                                            .accessibility_label(tr(
                                                locale,
                                                TextKey::LabDepthChannel,
                                            ))
                                            .on_change(cx.listener(
                                                |view, checked: &bool, _, cx| {
                                                    let val = *checked;
                                                    view.mutate_streaming_immediate(
                                                        move |st| st.depth_enabled = val,
                                                        cx,
                                                    );
                                                },
                                            )),
                                    ),
                            )
                    }),
            ),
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
