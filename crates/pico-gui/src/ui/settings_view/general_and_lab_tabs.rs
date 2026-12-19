use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::{OpenXrRuntimeChoice, UiLanguagePreference, UiLocale};

use super::{
    DropdownOptionItem, SettingsDropdownSpec, setting_title_block, settings_dropdown_popover,
};
use crate::i18n::{self, TextKey, tr};
use crate::state::HostCapabilityGates;
use crate::ui::ControlPanelView;
use crate::ui::theme::{GroupedCardPos, NativePalette, grouped_card_row, tabular_nums_features};

// =============================================================================
// 子 Tab 4：通用（7 项拼接分组卡，无重置按钮）
// =============================================================================

pub(super) fn render_general_tab(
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

pub(super) fn render_lab_tab(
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
