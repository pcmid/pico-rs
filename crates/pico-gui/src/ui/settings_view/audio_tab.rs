use gpui_kit::component::slider::Slider;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::{AudioOutputMode, UiLocale};

use super::{
    DropdownOptionItem, SettingsDropdownSpec, setting_title_block, settings_dropdown_popover,
};
use crate::i18n::{self, TextKey, tr};
use crate::state::{HostCapabilityGates, UiModalState};
use crate::ui::ControlPanelView;
use crate::ui::theme::{
    GroupedCardPos, NativePalette, grouped_card_row, native_secondary_button, tabular_nums_features,
};

// =============================================================================
// 子 Tab 3：音频（5 项拼接分组卡 + 底部居中「重置音频设置」胶囊）
// =============================================================================

pub(super) fn render_audio_tab(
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
