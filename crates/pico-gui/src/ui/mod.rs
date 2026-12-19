pub mod confirm_modal;
pub mod connection_view;
pub mod icons;
pub mod logs_view;
mod panel;
pub mod settings_view;
pub mod support_view;
pub mod system_diag_view;
pub mod theme;
pub mod tracking_view;
pub mod vst_color_picker;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use gpui_kit::component::VirtualListScrollHandle;
use gpui_kit::component::input::InputState;
use gpui_kit::component::slider::SliderState;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::{UiLanguagePreference, UiLocale};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::time::MonotonicNs;

use crate::i18n::{TextKey, tr};
use crate::ipc_client::{
    ControlIpcHandle, ControlLinkStatus, LinkTelemetrySample, StateSnapshotEnvelope,
    StreamingTelemetrySample, TrackingTelemetrySample,
};
use crate::prefs::GuiPreferencesStore;
use crate::state::{
    AgentControlState, LocalIpv4Interface, LogSubscriptionController, LogViewerState,
    ManualIpConnectState, NavPage, SettingsFormState, SettingsSubTab, ToastNotification,
    UiModalState, WirelessConfirmModalView,
};
use crate::ui::confirm_modal::{render_active_ui_modal, render_wireless_confirm_modal};
use crate::ui::connection_view::render_device_page;
use crate::ui::settings_view::render_settings_page;
use crate::ui::support_view::render_support_page;
use crate::ui::system_diag_view::render_system_diag_page;
use crate::ui::theme::NativePalette;

/// VST 拾色器中正在按住水平拖拽的自绘渐变滑轨类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VstTrackDrag {
    Hue,
    Transparency,
}

/// 原生 Windows PICO Connect 左侧固定导航栏宽度（px）。
pub const SIDEBAR_WIDTH_PX: f32 = 272.0;
/// 左侧导航胶囊宽度（px）。
pub const SIDEBAR_NAV_ITEM_WIDTH_PX: f32 = 224.0;
/// 左侧导航胶囊高度（px）。
pub const SIDEBAR_NAV_ITEM_HEIGHT_PX: f32 = 48.0;
/// 右侧顶部自定义可拖拽顶栏高度（px）。
pub const TOPBAR_HEIGHT_PX: f32 = 40.0;
/// 设置页 / 帮助中心 / 系统诊断居中卡片流限宽（px）。
pub const STANDARD_PAGE_MAX_W_PX: f32 = 622.0;
/// 已连接页底部面板限宽（px）。
pub const CONNECTED_PANEL_MAX_W_PX: f32 = 654.0;

/// 返回指定导航页的主体限宽（px）。
pub const fn page_max_width_px(page: NavPage) -> f32 {
    match page {
        NavPage::Device => CONNECTED_PANEL_MAX_W_PX,
        NavPage::Settings | NavPage::Support | NavPage::SystemDiag => STANDARD_PAGE_MAX_W_PX,
    }
}

pub struct ControlPanelView {
    ipc: ControlIpcHandle,
    runtime_paths: RuntimePaths,
    tokio_rt: Arc<tokio::runtime::Runtime>,
    pub gui_prefs: GuiPreferencesStore,
    pub pending_ui_language: Option<UiLanguagePreference>,
    pub ui_language_in_flight: bool,
    ui_language_pending_offline_sync: bool,
    ui_language_req_seq: u64,
    applied_chrome_locale: UiLocale,
    pub link_status: ControlLinkStatus,
    pub snapshot: StateSnapshotEnvelope,
    pub latest_link_telemetry: Option<LinkTelemetrySample>,
    pub latest_tracking_telemetry: Option<TrackingTelemetrySample>,
    pub latest_streaming_telemetry: Option<StreamingTelemetrySample>,
    pub agent_control: AgentControlState,

    pub log_subscription: LogSubscriptionController,
    pub log_subscription_notice: Option<String>,
    pub log_viewer: LogViewerState,
    pub settings: SettingsFormState,
    pub settings_sub_tab: SettingsSubTab,
    pub manual_connect: ManualIpConnectState,
    pub active_modal: UiModalState,
    pub toast: Option<ToastNotification>,
    pub local_interfaces: Vec<LocalIpv4Interface>,
    pub pulse_tick: u64,
    pub capabilities_matrix_expanded: bool,
    pub log_export_in_flight: bool,

    pub disconnect_in_flight: bool,
    pub disconnect_feedback: Option<Result<String, String>>,
    pub wireless_confirm_in_flight: bool,
    pub wireless_confirm_error: Option<String>,
    pub runtime_switch_in_flight: bool,

    allow_close_now: Arc<AtomicBool>,
    shutdown_requested: Arc<AtomicBool>,
    root_focus_handle: FocusHandle,
    modal_was_open: bool,
    syncing_controls: bool,
    controls_need_sync: bool,

    pub log_virtual_scroll: VirtualListScrollHandle,

    pub manual_ip_input: Entity<InputState>,
    pub log_search_input: Entity<InputState>,
    pub desktop_sharpen_slider: Entity<SliderState>,
    pub desktop_sharpen_input: Entity<InputState>,
    pub desktop_mipmap_slider: Entity<SliderState>,
    pub desktop_mipmap_input: Entity<InputState>,
    pub game_bitrate_slider: Entity<SliderState>,
    pub game_bitrate_input: Entity<InputState>,
    pub game_sharpen_slider: Entity<SliderState>,
    pub game_sharpen_input: Entity<InputState>,
    pub game_gamma_slider: Entity<SliderState>,
    pub game_gamma_input: Entity<InputState>,
    pub game_sensitivity_slider: Entity<SliderState>,
    pub game_sensitivity_input: Entity<InputState>,
    pub audio_mic_vol_slider: Entity<SliderState>,

    pub vst_hue_track_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub vst_transparency_track_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub vst_dragging_track: Option<VstTrackDrag>,
    pub vst_tolerance_slider: Entity<SliderState>,
    pub vst_smooth_slider: Entity<SliderState>,
    pub vst_r_input: Entity<InputState>,
    pub vst_g_input: Entity<InputState>,
    pub vst_b_input: Entity<InputState>,
    pub vst_t_input: Entity<InputState>,

    _subscriptions: Vec<Subscription>,
    _poll_task: Task<()>,
}

impl Render for ControlPanelView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let current_locale = self.current_locale();
        if current_locale != self.applied_chrome_locale {
            self.applied_chrome_locale = current_locale;
            window.set_window_title(tr(current_locale, TextKey::AppTitle));
            let entity = cx.entity().clone();
            window.defer(cx, move |window, cx| {
                entity.update(cx, |view, cx| {
                    let locale = view.current_locale();
                    view.apply_locale_chrome(locale, window, cx);
                });
            });
        }

        if self.controls_need_sync {
            self.controls_need_sync = false;
            let entity = cx.entity().clone();
            window.defer(cx, move |window, cx| {
                entity.update(cx, |view, cx| {
                    view.sync_all_settings_controls(window, cx);
                });
            });
        }

        let p = NativePalette::current();
        let active_page = self.log_subscription.current_page();

        let wireless_modal =
            WirelessConfirmModalView::from_snapshot(&self.snapshot, MonotonicNs::now());
        let has_wireless_modal = wireless_modal.is_some();
        let has_any_modal = has_wireless_modal || !matches!(self.active_modal, UiModalState::None);
        if (has_any_modal && !self.modal_was_open)
            || (has_any_modal && !self.root_focus_handle.contains_focused(window, cx))
            || window.focused(cx).is_none()
        {
            window.focus(&self.root_focus_handle, cx);
        }
        self.modal_was_open = has_any_modal;

        let page_content: AnyElement = match active_page {
            NavPage::Device => render_device_page(self, cx).into_any_element(),
            NavPage::Settings => render_settings_page(self, cx).into_any_element(),
            NavPage::Support => render_support_page(self, cx).into_any_element(),
            NavPage::SystemDiag => render_system_diag_page(self, cx).into_any_element(),
        };

        // 主内容区外层固定不滚动，由各页面内部独立滚动，确保「设置」与「系统与诊断」顶部二级分段栏常驻可视区。
        let body_el = div()
            .id("main-page-body")
            .flex_1()
            .h_full()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .child(page_content);

        div()
            .relative()
            .size_full()
            .track_focus(&self.root_focus_handle)
            .bg(p.window_bg)
            .text_color(p.text_primary)
            .capture_key_down(cx.listener(|view, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key.as_str() == "escape"
                    && ev.keystroke.modifiers == Modifiers::default()
                    && view.handle_escape_key(window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .child(
                h_flex()
                    .size_full()
                    .child(self.render_sidebar(&p, cx))
                    .child(
                        v_flex()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .bg(p.main_bg)
                            .child(self.render_topbar(&p, cx))
                            .child(body_el)
                            .when_some(self.render_toast(&p), |this, toast_el| {
                                this.child(toast_el)
                            }),
                    ),
            )
            // 无线 30 秒接入确认弹窗（最高优先级）
            .when_some(wireless_modal, |this, modal| {
                this.child(render_wireless_confirm_modal(
                    &modal,
                    self.wireless_confirm_in_flight,
                    self.wireless_confirm_error.as_deref(),
                    self.current_locale(),
                    cx,
                ))
            })
            // 其余统一模态弹窗（无无线确认激活时渲染）
            .when(!has_wireless_modal, |this| {
                this.when_some(render_active_ui_modal(self, cx), |inner, modal_el| {
                    inner.child(modal_el)
                })
            })
    }
}
