mod dialogs;
mod network_modals;

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::*;

use self::dialogs::{
    render_close_tray_ask_modal, render_developer_mode_confirm_modal,
    render_high_bitrate_warning_modal, render_high_quality_confirm_modal,
    render_openxr_switch_failed_modal, render_reset_audio_settings_confirm_modal,
    render_reset_game_settings_confirm_modal, render_streaming_quit_confirm_modal,
    render_ultra_bitrate_warning_modal,
};
use self::network_modals::{render_local_ip_list_modal, render_manual_peer_connect_modal};
use crate::state::UiModalState;
use crate::ui::ControlPanelView;
use crate::ui::theme::{
    NativeButton, NativePalette, native_disconnect_button, native_primary_button,
    native_secondary_button,
};
use crate::ui::vst_color_picker::render_vst_color_picker_modal;

pub use self::dialogs::render_stop_agent_confirm_modal;
pub use self::network_modals::render_wireless_confirm_modal;

/// 原生 480px 宽、`16px` 圆角弹窗外壳（高度封顶 `520px`，确保 `600px` 基准窗口下上下圆角完整不被裁切）。
pub(super) fn native_modal_shell(
    id: &'static str,
    p: NativePalette,
    content: impl IntoElement,
) -> AnyElement {
    div()
        .id((id, 0u32))
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(p.modal_backdrop)
        .p_6()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            v_flex()
                .id(id)
                .w(px(480.))
                .max_w_full()
                .max_h(px(520.))
                .overflow_hidden()
                .gap_5()
                .p_6()
                .rounded(px(16.))
                .bg(p.modal_surface)
                .border_1()
                .border_color(p.card_border)
                .shadow_lg()
                .child(content),
        )
        .into_any_element()
}

/// 渲染统一模态弹窗状态机中的当前弹窗。
pub fn render_active_ui_modal(
    view: &ControlPanelView,
    cx: &mut Context<ControlPanelView>,
) -> Option<AnyElement> {
    let p = NativePalette::current();
    let locale = view.current_locale();
    match &view.active_modal {
        UiModalState::None => None,
        UiModalState::CloseTrayAsk => Some(render_close_tray_ask_modal(locale, p, cx)),
        UiModalState::StreamingQuitConfirm(risk) => {
            Some(render_streaming_quit_confirm_modal(risk, locale, p, cx))
        }
        UiModalState::StopAgentConfirm(risk) => Some(render_stop_agent_confirm_modal(
            risk,
            view.agent_control.is_stopping(),
            locale,
            cx,
        )),
        UiModalState::LocalIpList => Some(render_local_ip_list_modal(
            &view.local_interfaces,
            view.snapshot.state.manual_detect_endpoint.as_deref(),
            locale,
            p,
            cx,
        )),
        UiModalState::ManualPeerConnect => {
            Some(render_manual_peer_connect_modal(view, locale, p, cx))
        }
        UiModalState::HighQualityConfirm { target } => {
            Some(render_high_quality_confirm_modal(*target, locale, p, cx))
        }
        UiModalState::HighBitrateWarning {
            bitrate_mbps,
            recommended_mbps,
        } => Some(render_high_bitrate_warning_modal(
            *bitrate_mbps,
            *recommended_mbps,
            locale,
            p,
            cx,
        )),
        UiModalState::UltraBitrateWarning {
            bitrate_mbps,
            countdown_remaining_secs,
        } => Some(render_ultra_bitrate_warning_modal(
            *bitrate_mbps,
            *countdown_remaining_secs,
            locale,
            p,
            cx,
        )),
        UiModalState::DeveloperModeConfirm => {
            Some(render_developer_mode_confirm_modal(locale, p, cx))
        }
        UiModalState::OpenXrSwitchFailed { detail } => {
            Some(render_openxr_switch_failed_modal(detail, locale, p, cx))
        }
        UiModalState::ResetGameSettingsConfirm => {
            Some(render_reset_game_settings_confirm_modal(locale, p, cx))
        }
        UiModalState::ResetAudioSettingsConfirm => {
            Some(render_reset_audio_settings_confirm_modal(locale, p, cx))
        }
        UiModalState::VstColorPicker(session) => {
            Some(render_vst_color_picker_modal(view, session, cx).into_any_element())
        }
    }
}

/// 统一确认弹窗模板（标题 + 正文/自定义中间内容 + 48px 全圆角单/双按钮栏）。
pub(super) fn render_confirm_modal_template(
    dialog_id: &'static str,
    title: impl Into<SharedString>,
    body: AnyElement,
    actions: AnyElement,
    p: NativePalette,
) -> AnyElement {
    native_modal_shell(
        dialog_id,
        p,
        v_flex()
            .w_full()
            .gap_4()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text_primary)
                    .child(title.into()),
            )
            .child(body)
            .child(actions),
    )
}

pub(super) fn modal_body_text(text: impl Into<SharedString>, p: NativePalette) -> AnyElement {
    div()
        .text_sm()
        .text_color(p.text_secondary)
        .child(text.into())
        .into_any_element()
}

pub(super) fn modal_risk_list_box(lines: Vec<String>, p: NativePalette) -> Div {
    v_flex()
        .w_full()
        .gap_1p5()
        .p_3p5()
        .rounded(px(10.))
        .bg(p.main_bg)
        .border_1()
        .border_color(p.card_border)
        .children(
            lines
                .into_iter()
                .map(|line| div().text_xs().text_color(p.text_secondary).child(line)),
        )
}

pub(super) fn modal_dual_buttons(left: impl IntoElement, right: impl IntoElement) -> AnyElement {
    h_flex()
        .w_full()
        .gap_3()
        .child(left)
        .child(right)
        .into_any_element()
}

pub(super) fn modal_pill_secondary(
    id: &'static str,
    label: impl Into<SharedString>,
    p: NativePalette,
) -> NativeButton {
    native_secondary_button(id, p)
        .flex_1()
        .h(px(48.))
        .rounded_full()
        .label(label.into())
}

pub(super) fn modal_pill_primary(
    id: &'static str,
    label: impl Into<SharedString>,
    p: NativePalette,
) -> NativeButton {
    native_primary_button(id, p)
        .flex_1()
        .h(px(48.))
        .rounded_full()
        .label(label.into())
}

pub(super) fn modal_pill_danger(
    id: &'static str,
    label: impl Into<SharedString>,
    p: NativePalette,
) -> NativeButton {
    native_disconnect_button(id, p)
        .flex_1()
        .h(px(48.))
        .rounded_full()
        .label(label.into())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_text_dual_confirm_modal(
    dialog_id: &'static str,
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    cancel_id: &'static str,
    cancel_label: impl Into<SharedString>,
    on_cancel: impl Fn(&mut ControlPanelView, &ClickEvent, &mut Window, &mut Context<ControlPanelView>)
    + 'static,
    confirm_id: &'static str,
    confirm_label: impl Into<SharedString>,
    on_confirm: impl Fn(&mut ControlPanelView, &ClickEvent, &mut Window, &mut Context<ControlPanelView>)
    + 'static,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> AnyElement {
    render_confirm_modal_template(
        dialog_id,
        title,
        modal_body_text(body, p),
        modal_dual_buttons(
            modal_pill_secondary(cancel_id, cancel_label, p).on_click(cx.listener(on_cancel)),
            modal_pill_primary(confirm_id, confirm_label, p).on_click(cx.listener(on_confirm)),
        ),
        p,
    )
}
