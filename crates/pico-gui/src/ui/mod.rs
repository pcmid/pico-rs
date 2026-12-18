pub mod confirm_modal;
pub mod connection_view;
pub mod icons;
pub mod logs_view;
pub mod settings_view;
pub mod support_view;
pub mod system_diag_view;
pub mod theme;
pub mod tracking_view;
pub mod vst_color_picker;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::slider::{SliderEvent, SliderState, SliderValue};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, IconName, Sizable as _, VirtualListScrollHandle, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::{
    ColorMode, ConnectionStateView, ControlCommand, DiagnosticLogLevel, MIN_VR_BITRATE_MBPS,
    OpenXrRuntimeChoice, UiLanguagePreference, UiLocale, VrCodecPreference, VrResolutionPreset,
    max_vr_bitrate_mbps,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::time::MonotonicNs;
use tokio::sync::mpsc;

use crate::agent_launcher::{DEFAULT_AGENT_STARTUP_TIMEOUT, launch_agent_and_wait};
use crate::export::{export_local_diagnostic_logs, resolve_local_docs_dir};
use crate::i18n::{self, TextKey, tr};
use crate::ipc_client::{
    ControlClientError, ControlIpcHandle, ControlLinkStatus, LinkTelemetrySample, LogBatchEvent,
    StateSnapshotEnvelope, StreamingTelemetrySample, TrackingTelemetrySample,
    blocking_shutdown_agent_with_timeout,
};
use crate::prefs::GuiPreferencesStore;
use crate::state::{
    AgentControlState, AgentServiceStatus, BITRATE_WARNING_DELAY_MS, BitrateWarningOutcome,
    CloseWindowDecision, EditableConnectPolicy, LocalIpv4Interface, LogSubscriptionController,
    LogViewerState, ManualIpConnectState, NavPage, SLIDER_DEBOUNCE_MS, SettingsFormState,
    SettingsSubTab, StopCommandFailure, StopRequestOutcome, SystemDiagSubTab, ToastNotification,
    UiModalState, VstColorPickerSession, WirelessConfirmModalView, decide_window_close_action,
    enumerate_local_ipv4_interfaces, is_active_session_dp_vr,
    should_clear_log_subscription_notice_on_reconnect, validate_manual_ipv4_target_for_locale,
};
use crate::ui::confirm_modal::{render_active_ui_modal, render_wireless_confirm_modal};
use crate::ui::connection_view::render_device_page;
use crate::ui::icons::{GUEST_AVATAR_SVG, WINDOW_CLOSE_SVG, WINDOW_MINIMIZE_SVG};
use crate::ui::settings_view::render_settings_page;
use crate::ui::support_view::render_support_page;
use crate::ui::system_diag_view::render_system_diag_page;
use crate::ui::theme::NativePalette;
use crate::ui::vst_color_picker::{
    normalize_track_ratio, track_ratio_to_hue_deg, track_ratio_to_transparency_pct,
};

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

/// 等待 `ShutdownAgent` 确认回包后连接断开的最长宽限时长（防止异常服务端永久卡在「正在停止…」）。
const STOP_AGENT_DISCONNECT_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

enum StopAgentAsyncOutcome {
    Command(Result<(), StopCommandFailure>),
    WaitTimeout,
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

impl ControlPanelView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ipc: ControlIpcHandle,
        mut log_rx: mpsc::Receiver<LogBatchEvent>,
        runtime_paths: RuntimePaths,
        tokio_rt: Arc<tokio::runtime::Runtime>,
        allow_close_now: Arc<AtomicBool>,
        shutdown_requested: Arc<AtomicBool>,
        enable_startup_autostart: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_snapshot = ipc.latest_state();
        let initial_link_telemetry = ipc.latest_link_telemetry();
        let initial_tracking_telemetry = ipc.latest_tracking_telemetry();
        let initial_streaming_telemetry = ipc.latest_streaming_telemetry();
        let settings = SettingsFormState::from_daemon_state(&initial_snapshot.state);
        let init_s = &settings.draft_streaming;
        let gui_prefs = GuiPreferencesStore::load_default_env();
        let initial_locale = initial_snapshot.state.ui_language.resolve_system();
        window.set_window_title(tr(initial_locale, TextKey::AppTitle));
        let local_interfaces = enumerate_local_ipv4_interfaces();

        let manual_ip_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(initial_locale, TextKey::ManualIpPlaceholder))
        });
        let log_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(initial_locale, TextKey::LogSearchPlaceholder))
        });

        // 桌面显示滑块与输入
        let desktop_sharpen_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(f32::from(init_s.desktop_sharpen_pct))
        });
        let desktop_sharpen_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(init_s.desktop_sharpen_pct.to_string())
        });

        let desktop_mipmap_slider = cx.new(|_| {
            SliderState::new()
                .min(-1.0)
                .max(0.5)
                .step(0.01)
                .default_value(init_s.desktop_mipmap_bias as f32)
        });
        let desktop_mipmap_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(format!("{:.2}", init_s.desktop_mipmap_bias))
        });

        // 游戏显示滑块与输入
        let br_min = MIN_VR_BITRATE_MBPS;
        let br_max = max_vr_bitrate_mbps(init_s.game_resolution, init_s.game_codec);
        let br_val = init_s.active_game_bitrate_mbps();
        let game_bitrate_slider = cx.new(|_| {
            SliderState::new()
                .min(f32::from(br_min))
                .max(f32::from(br_max))
                .step(1.0)
                .default_value(f32::from(br_val))
        });
        let game_bitrate_input =
            cx.new(|cx| InputState::new(window, cx).default_value(br_val.to_string()));

        let game_sharpen_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(f32::from(init_s.game_sharpen_pct))
        });
        let game_sharpen_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(init_s.game_sharpen_pct.to_string())
        });

        let game_gamma_slider = cx.new(|_| {
            SliderState::new()
                .min(0.5)
                .max(1.5)
                .step(0.01)
                .default_value(init_s.game_gamma_ui as f32)
        });
        let game_gamma_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(format!("{:.2}", init_s.game_gamma_ui))
        });

        let game_sensitivity_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(f32::from(init_s.game_controller_sensitivity_pct))
        });
        let game_sensitivity_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(init_s.game_controller_sensitivity_pct.to_string())
        });

        // 音频：一体机虚拟麦克风增益滑块（0..=100，默认 50 对应 1.0x 原音量）
        let audio_mic_vol_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(f32::from(init_s.audio_mic_volume_pct))
        });

        let root_focus_handle = cx.focus_handle();
        window.focus(&root_focus_handle, cx);
        let window_handle = window.window_handle();
        let entity_weak = cx.weak_entity();

        // VST 360×520 拾色器滑块与输入（H / T 使用自绘渐变滑轨，容差与平滑使用常规数值滑块）
        let vst_hue_track_bounds = Rc::new(Cell::new(Bounds::default()));
        let vst_transparency_track_bounds = Rc::new(Cell::new(Bounds::default()));
        let vst_tolerance_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(42.0)
        });
        let vst_smooth_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(20.0)
        });
        let vst_r_input = cx.new(|cx| InputState::new(window, cx).default_value("0"));
        let vst_g_input = cx.new(|cx| InputState::new(window, cx).default_value("255"));
        let vst_b_input = cx.new(|cx| InputState::new(window, cx).default_value("0"));
        let vst_t_input = cx.new(|cx| InputState::new(window, cx).default_value("100"));

        let mut subscriptions = Vec::new();
        subscriptions.push(
            cx.intercept_keystrokes(move |ev: &KeystrokeEvent, window, cx| {
                if window.window_handle() != window_handle {
                    return;
                }
                if ev.keystroke.key.as_str() == "escape"
                    && ev.keystroke.modifiers == Modifiers::default()
                {
                    let handled = entity_weak
                        .update(cx, |view, cx| view.handle_escape_key(window, cx))
                        .unwrap_or(false);
                    if handled {
                        cx.stop_propagation();
                    }
                }
            }),
        );

        // 手动 IP 与日志搜索订阅
        subscriptions.push(cx.subscribe(
            &manual_ip_input,
            |this, state, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    this.manual_connect.input = state.read(cx).value().to_string();
                    this.manual_connect.validation_error = None;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.manual_connect.input = state.read(cx).value().to_string();
                    this.submit_manual_ip_probe(cx);
                }
                _ => {}
            },
        ));

        subscriptions.push(cx.subscribe(
            &log_search_input,
            |this, state, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.log_viewer.search_query = state.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));

        // 6 组设置滑块 & 数值输入框统一双向防抖绑定
        Self::bind_debounced_pct_slider_input(
            &mut subscriptions,
            (&desktop_sharpen_slider, &desktop_sharpen_input),
            window,
            cx,
            |s| s.draft_streaming.desktop_sharpen_pct,
            |s, pct| s.set_desktop_sharpen_pct(pct).is_ok(),
        );
        Self::bind_debounced_slider_input(
            &mut subscriptions,
            (&desktop_mipmap_slider, &desktop_mipmap_input),
            window,
            cx,
            |this, val| {
                let rounded = (f64::from(val) * 100.0).round() / 100.0;
                this.settings
                    .set_desktop_mipmap_bias(rounded)
                    .ok()
                    .map(|clamped| format!("{clamped:.2}"))
            },
            |this, raw| {
                let parsed = raw
                    .parse::<f64>()
                    .unwrap_or(this.settings.draft_streaming.desktop_mipmap_bias);
                let rounded = (parsed * 100.0).round() / 100.0;
                this.settings
                    .set_desktop_mipmap_bias(rounded)
                    .ok()
                    .map(|clamped| (clamped as f32, format!("{clamped:.2}")))
            },
            None,
        );
        Self::bind_debounced_slider_input(
            &mut subscriptions,
            (&game_bitrate_slider, &game_bitrate_input),
            window,
            cx,
            |this, val| {
                let mbps = val.round().clamp(20.0, 1000.0) as u16;
                Some(this.settings.set_active_game_bitrate_mbps(mbps).to_string())
            },
            |this, raw| {
                let parsed = raw
                    .parse::<f64>()
                    .map(|v| v.round().clamp(0.0, 2000.0) as u16)
                    .unwrap_or_else(|_| this.settings.draft_streaming.active_game_bitrate_mbps());
                let clamped = this.settings.set_active_game_bitrate_mbps(parsed);
                Some((f32::from(clamped), clamped.to_string()))
            },
            Some(Self::schedule_bitrate_warning),
        );
        Self::bind_debounced_pct_slider_input(
            &mut subscriptions,
            (&game_sharpen_slider, &game_sharpen_input),
            window,
            cx,
            |s| s.draft_streaming.game_sharpen_pct,
            |s, pct| s.set_game_sharpen_pct(pct).is_ok(),
        );
        Self::bind_debounced_slider_input(
            &mut subscriptions,
            (&game_gamma_slider, &game_gamma_input),
            window,
            cx,
            |this, val| {
                let rounded = (f64::from(val).clamp(0.5, 1.5) * 100.0).round() / 100.0;
                let dp_vr = is_active_session_dp_vr(&this.snapshot.state);
                this.settings
                    .set_game_gamma_ui(rounded, dp_vr)
                    .ok()
                    .map(|_| {
                        let g = this.settings.draft_streaming.game_gamma_ui;
                        format!("{g:.2}")
                    })
            },
            |this, raw| {
                let parsed = raw
                    .parse::<f64>()
                    .unwrap_or(this.settings.draft_streaming.game_gamma_ui);
                let rounded = (parsed.clamp(0.5, 1.5) * 100.0).round() / 100.0;
                let dp_vr = is_active_session_dp_vr(&this.snapshot.state);
                this.settings
                    .set_game_gamma_ui(rounded, dp_vr)
                    .ok()
                    .map(|_| {
                        let g = this.settings.draft_streaming.game_gamma_ui;
                        (g as f32, format!("{g:.2}"))
                    })
            },
            None,
        );
        Self::bind_debounced_pct_slider_input(
            &mut subscriptions,
            (&game_sensitivity_slider, &game_sensitivity_input),
            window,
            cx,
            |s| s.draft_streaming.game_controller_sensitivity_pct,
            |s, pct| s.set_controller_sensitivity_pct(pct).is_ok(),
        );

        // 音频：一体机麦克风音量滑块（0..=100 实时防抖下发与持久化）
        subscriptions.push(cx.subscribe_in(
            &audio_mic_vol_slider,
            window,
            |this, _, event: &SliderEvent, _, cx| {
                if this.syncing_controls {
                    return;
                }
                if !this.service_status().allows_mutations() {
                    this.controls_need_sync = true;
                    cx.notify();
                    return;
                }
                this.reconcile_settings_with_latest_ipc();
                let val = match event {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                };
                let pct = val.round().clamp(0.0, 100.0) as u8;
                let _ = this.settings.set_audio_mic_volume_pct(pct);
                this.schedule_debounced_streaming_send(cx);
                cx.notify();
            },
        ));

        // VST 拾色器容差/平滑滑块与 R/G/B/T 输入订阅
        subscriptions.push(cx.subscribe_in(
            &vst_tolerance_slider,
            window,
            |this, _, event: &SliderEvent, _, cx| {
                if this.syncing_controls {
                    return;
                }
                let pct = match event {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => f64::from(v.start()),
                };
                if let UiModalState::VstColorPicker(session) = &mut this.active_modal {
                    session.set_tolerance_pct(pct);
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &vst_smooth_slider,
            window,
            |this, _, event: &SliderEvent, _, cx| {
                if this.syncing_controls {
                    return;
                }
                let pct = match event {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => f64::from(v.start()),
                };
                if let UiModalState::VstColorPicker(session) = &mut this.active_modal {
                    session.set_smooth_pct(pct);
                    cx.notify();
                }
            },
        ));

        for channel in 0..4usize {
            let input_entity = match channel {
                0 => vst_r_input.clone(),
                1 => vst_g_input.clone(),
                2 => vst_b_input.clone(),
                _ => vst_t_input.clone(),
            };
            subscriptions.push(cx.subscribe_in(
                &input_entity,
                window,
                move |this, state, event: &InputEvent, window, cx| {
                    if this.syncing_controls
                        || !matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur)
                    {
                        return;
                    }
                    let raw = state.read(cx).value().trim().to_owned();
                    let Ok(num) = raw.parse::<f64>() else {
                        this.sync_vst_picker_inputs(window, cx);
                        return;
                    };
                    if let UiModalState::VstColorPicker(session) = &mut this.active_modal {
                        if channel < 3 {
                            let (mut r, mut g, mut b) = session.rgb_u8();
                            let clamped = num.round().clamp(0.0, 255.0) as u8;
                            match channel {
                                0 => r = clamped,
                                1 => g = clamped,
                                _ => b = clamped,
                            }
                            session.set_rgb_u8(r, g, b);
                        } else {
                            session.set_transparency_pct(num.clamp(0.0, 100.0));
                        }
                        this.sync_vst_picker_controls(window, cx);
                        cx.notify();
                    }
                },
            ));
        }

        let mut state_rx = ipc.state_receiver();
        let mut link_rx = ipc.link_receiver();
        let initial_link = link_rx.borrow_and_update().clone();
        let mut link_telemetry_rx = ipc.link_telemetry_receiver();
        let mut tracking_telemetry_rx = ipc.tracking_telemetry_receiver();
        let mut streaming_telemetry_rx = ipc.streaming_telemetry_receiver();
        let poll_ipc = ipc.clone();

        let poll_task = cx.spawn(async move |this, cx| {
            let mut last_countdown_sec: Option<u64> = None;
            let mut tick_count: u64 = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                tick_count = tick_count.wrapping_add(1);

                let state_changed = state_rx.has_changed().unwrap_or(false);
                let next_state = state_changed.then(|| state_rx.borrow_and_update().clone());

                let link_changed = link_rx.has_changed().unwrap_or(false);
                let next_link = link_changed.then(|| link_rx.borrow_and_update().clone());

                let link_tele_changed = link_telemetry_rx.has_changed().unwrap_or(false);
                let next_link_tele =
                    link_tele_changed.then(|| *link_telemetry_rx.borrow_and_update());

                let tracking_tele_changed = tracking_telemetry_rx.has_changed().unwrap_or(false);
                let next_tracking_tele = tracking_tele_changed
                    .then(|| tracking_telemetry_rx.borrow_and_update().clone());

                let streaming_tele_changed = streaming_telemetry_rx.has_changed().unwrap_or(false);
                let next_streaming_tele = streaming_tele_changed
                    .then(|| streaming_telemetry_rx.borrow_and_update().clone());

                let mut batches = Vec::new();
                while let Ok(batch) = log_rx.try_recv() {
                    batches.push(batch);
                }
                let client_dropped = poll_ipc.take_client_dropped_logs();

                let keep_running = this.update(cx, |view, cx| {
                    let mut dirty = false;

                    if let Some(env) = next_state {
                        let still_confirming = matches!(
                            env.state.connection_state,
                            ConnectionStateView::AwaitingWirelessConfirm(_)
                        );
                        if !still_confirming {
                            view.wireless_confirm_in_flight = false;
                            view.wireless_confirm_error = None;
                        }
                        view.agent_control.on_snapshot_updated(&env.state);
                        if matches!(view.active_modal, UiModalState::StopAgentConfirm(_)) {
                            match view.agent_control.pending_stop_confirm() {
                                Some(risk) => {
                                    view.active_modal =
                                        UiModalState::StopAgentConfirm(risk.clone());
                                }
                                None => {
                                    view.active_modal = UiModalState::None;
                                }
                            }
                        }
                        let prev_draft = view.settings.draft_streaming.clone();
                        view.settings.sync_from_daemon(&env.state);
                        if view.settings.draft_streaming != prev_draft {
                            view.controls_need_sync = true;
                        }
                        if view.pending_ui_language == Some(env.state.ui_language) {
                            view.pending_ui_language = None;
                            view.ui_language_in_flight = false;
                            view.ui_language_pending_offline_sync = false;
                        } else if !view.ui_language_pending_offline_sync
                            && !view.ui_language_in_flight
                        {
                            view.pending_ui_language = None;
                        }
                        view.snapshot = env;
                        dirty = true;
                    }
                    if let Some(link) = next_link {
                        let prev_connected = view.link_status.is_connected();
                        let next_connected = link.is_connected();
                        let became_connected = should_clear_log_subscription_notice_on_reconnect(
                            prev_connected,
                            next_connected,
                        );
                        if !next_connected {
                            view.latest_link_telemetry = None;
                            view.latest_tracking_telemetry = None;
                            view.latest_streaming_telemetry = None;
                        }
                        if became_connected {
                            view.log_subscription_notice = None;
                        }
                        view.agent_control.on_link_status_changed(&link);
                        if !next_connected
                            && matches!(view.active_modal, UiModalState::StopAgentConfirm(_))
                        {
                            view.active_modal = UiModalState::None;
                        }
                        view.link_status = link;
                        view.maybe_autostart_agent(cx);
                        dirty = true;
                    }
                    if view.link_status.is_connected() && view.ui_language_pending_offline_sync {
                        view.ui_language_pending_offline_sync = false;
                        if let Some(pref) = view.pending_ui_language {
                            if view.snapshot.state.ui_language == pref {
                                view.pending_ui_language = None;
                            } else {
                                view.dispatch_set_ui_language(pref, cx);
                            }
                        }
                    }
                    if let Some(tele) = next_link_tele {
                        view.latest_link_telemetry = tele;
                        dirty = true;
                    }
                    if let Some(tele) = next_tracking_tele {
                        view.latest_tracking_telemetry = tele;
                        dirty = true;
                    }
                    if let Some(tele) = next_streaming_tele {
                        view.latest_streaming_telemetry = tele;
                        dirty = true;
                    }
                    if !batches.is_empty() || client_dropped > 0 {
                        for b in batches {
                            view.log_viewer.ingest_batch(b.dropped_logs, b.entries);
                        }
                        view.log_viewer.add_client_dropped(client_dropped);
                        dirty = true;
                    }

                    // 设备页未连接态 3 点轮播脉冲（每 300ms 切一次，约 1 秒周期）
                    if tick_count.is_multiple_of(3)
                        && view.log_subscription.current_page() == NavPage::Device
                        && view.service_status().is_online()
                        && !matches!(
                            view.snapshot.state.connection_state,
                            ConnectionStateView::Authorized(_)
                        )
                    {
                        view.pulse_tick = view.pulse_tick.wrapping_add(1);
                        dirty = true;
                    }

                    // 超高码率 3 秒强制倒计时（每 1 秒递减）
                    if tick_count.is_multiple_of(10)
                        && view.active_modal.tick_ultra_bitrate_countdown()
                    {
                        dirty = true;
                    }

                    // 4 秒 Toast 自动过期
                    let now = MonotonicNs::now();
                    if let Some(toast) = &view.toast
                        && toast.is_expired(now)
                    {
                        view.toast = None;
                        dirty = true;
                    }

                    // 无线确认弹窗激活时按秒刷新剩余倒计时
                    let current_sec = WirelessConfirmModalView::from_snapshot(&view.snapshot, now)
                        .map(|m| m.remaining_secs);
                    if current_sec != last_countdown_sec {
                        last_countdown_sec = current_sec;
                        dirty = true;
                    }

                    if dirty {
                        cx.notify();
                    }
                });

                if keep_running.is_err() {
                    break;
                }
            }
        });

        let mut panel = Self {
            ipc,
            runtime_paths,
            tokio_rt,
            gui_prefs,
            pending_ui_language: None,
            ui_language_in_flight: false,
            ui_language_pending_offline_sync: false,
            ui_language_req_seq: 0,
            applied_chrome_locale: initial_locale,
            link_status: initial_link,
            snapshot: initial_snapshot,
            latest_link_telemetry: initial_link_telemetry,
            latest_tracking_telemetry: initial_tracking_telemetry,
            latest_streaming_telemetry: initial_streaming_telemetry,
            agent_control: AgentControlState::with_startup_autostart(enable_startup_autostart),
            log_subscription: LogSubscriptionController::default(),
            log_subscription_notice: None,
            log_viewer: LogViewerState::default(),
            settings,
            settings_sub_tab: SettingsSubTab::DesktopDisplay,
            manual_connect: ManualIpConnectState::default(),
            active_modal: UiModalState::None,
            toast: None,
            local_interfaces,
            pulse_tick: 0,
            capabilities_matrix_expanded: false,
            log_export_in_flight: false,
            disconnect_in_flight: false,
            disconnect_feedback: None,
            wireless_confirm_in_flight: false,
            wireless_confirm_error: None,
            runtime_switch_in_flight: false,
            allow_close_now,
            shutdown_requested,
            root_focus_handle,
            modal_was_open: false,
            syncing_controls: false,
            controls_need_sync: false,
            log_virtual_scroll: VirtualListScrollHandle::new(),
            manual_ip_input,
            log_search_input,
            desktop_sharpen_slider,
            desktop_sharpen_input,
            desktop_mipmap_slider,
            desktop_mipmap_input,
            game_bitrate_slider,
            game_bitrate_input,
            game_sharpen_slider,
            game_sharpen_input,
            game_gamma_slider,
            game_gamma_input,
            game_sensitivity_slider,
            game_sensitivity_input,
            audio_mic_vol_slider,
            vst_hue_track_bounds,
            vst_transparency_track_bounds,
            vst_dragging_track: None,
            vst_tolerance_slider,
            vst_smooth_slider,
            vst_r_input,
            vst_g_input,
            vst_b_input,
            vst_t_input,
            _subscriptions: subscriptions,
            _poll_task: poll_task,
        };
        panel
            .agent_control
            .on_link_status_changed(&panel.link_status);
        panel.maybe_autostart_agent(cx);
        panel
    }

    fn set_slider_silently(
        &mut self,
        slider: &Entity<SliderState>,
        val: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.syncing_controls = true;
        slider.update(cx, |s, cx| {
            s.set_value(SliderValue::Single(val), window, cx);
        });
        self.syncing_controls = false;
    }

    fn set_input_silently(
        &mut self,
        input: &Entity<InputState>,
        val: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.syncing_controls = true;
        input.update(cx, |i, cx| {
            i.set_value(val, window, cx);
        });
        self.syncing_controls = false;
    }

    fn sync_all_settings_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let s = self.settings.draft_streaming.clone();
        let br_min = MIN_VR_BITRATE_MBPS;
        let br_max = max_vr_bitrate_mbps(s.game_resolution, s.game_codec);
        let br_val = s.active_game_bitrate_mbps();
        self.syncing_controls = true;
        self.desktop_sharpen_slider.update(cx, |st, cx| {
            st.set_value(
                SliderValue::Single(f32::from(s.desktop_sharpen_pct)),
                window,
                cx,
            );
        });
        self.desktop_sharpen_input.update(cx, |st, cx| {
            st.set_value(s.desktop_sharpen_pct.to_string(), window, cx);
        });
        self.desktop_mipmap_slider.update(cx, |st, cx| {
            st.set_value(
                SliderValue::Single(s.desktop_mipmap_bias as f32),
                window,
                cx,
            );
        });
        self.desktop_mipmap_input.update(cx, |st, cx| {
            st.set_value(format!("{:.2}", s.desktop_mipmap_bias), window, cx);
        });
        self.game_bitrate_slider.update(cx, |st, cx| {
            st.set_min(f32::from(br_min), window, cx);
            st.set_max(f32::from(br_max), window, cx);
            st.set_value(SliderValue::Single(f32::from(br_val)), window, cx);
        });
        self.game_bitrate_input.update(cx, |st, cx| {
            st.set_value(br_val.to_string(), window, cx);
        });
        self.game_sharpen_slider.update(cx, |st, cx| {
            st.set_value(
                SliderValue::Single(f32::from(s.game_sharpen_pct)),
                window,
                cx,
            );
        });
        self.game_sharpen_input.update(cx, |st, cx| {
            st.set_value(s.game_sharpen_pct.to_string(), window, cx);
        });
        self.game_gamma_slider.update(cx, |st, cx| {
            st.set_value(SliderValue::Single(s.game_gamma_ui as f32), window, cx);
        });
        self.game_gamma_input.update(cx, |st, cx| {
            st.set_value(format!("{:.2}", s.game_gamma_ui), window, cx);
        });
        self.game_sensitivity_slider.update(cx, |st, cx| {
            st.set_value(
                SliderValue::Single(f32::from(s.game_controller_sensitivity_pct)),
                window,
                cx,
            );
        });
        self.game_sensitivity_input.update(cx, |st, cx| {
            st.set_value(s.game_controller_sensitivity_pct.to_string(), window, cx);
        });
        self.audio_mic_vol_slider.update(cx, |st, cx| {
            st.set_value(
                SliderValue::Single(f32::from(s.audio_mic_volume_pct)),
                window,
                cx,
            );
        });
        self.syncing_controls = false;
    }

    fn sync_vst_picker_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let UiModalState::VstColorPicker(session) = &self.active_modal else {
            return;
        };
        let tol_pct = session.tolerance_pct() as f32;
        let smooth_pct = session.smooth_pct() as f32;
        let (r, g, b) = session.rgb_u8();
        let t = session.transparency_pct();

        self.syncing_controls = true;
        self.vst_tolerance_slider.update(cx, |st, cx| {
            st.set_value(SliderValue::Single(tol_pct), window, cx);
        });
        self.vst_smooth_slider.update(cx, |st, cx| {
            st.set_value(SliderValue::Single(smooth_pct), window, cx);
        });
        self.vst_r_input.update(cx, |st, cx| {
            st.set_value(r.to_string(), window, cx);
        });
        self.vst_g_input.update(cx, |st, cx| {
            st.set_value(g.to_string(), window, cx);
        });
        self.vst_b_input.update(cx, |st, cx| {
            st.set_value(b.to_string(), window, cx);
        });
        self.vst_t_input.update(cx, |st, cx| {
            st.set_value(t.to_string(), window, cx);
        });
        self.syncing_controls = false;
    }

    fn sync_vst_picker_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let UiModalState::VstColorPicker(session) = &self.active_modal else {
            return;
        };
        let (r, g, b) = session.rgb_u8();
        let t = session.transparency_pct();
        self.syncing_controls = true;
        self.vst_r_input.update(cx, |st, cx| {
            st.set_value(r.to_string(), window, cx);
        });
        self.vst_g_input.update(cx, |st, cx| {
            st.set_value(g.to_string(), window, cx);
        });
        self.vst_b_input.update(cx, |st, cx| {
            st.set_value(b.to_string(), window, cx);
        });
        self.vst_t_input.update(cx, |st, cx| {
            st.set_value(t.to_string(), window, cx);
        });
        self.syncing_controls = false;
    }

    pub fn service_status(&self) -> AgentServiceStatus {
        self.agent_control.service_status(&self.link_status)
    }

    pub fn switch_page(&mut self, page: NavPage, cx: &mut Context<Self>) {
        if page == NavPage::Device {
            self.local_interfaces = enumerate_local_ipv4_interfaces();
        }
        if let Some(next_sub_level) = self.log_subscription.switch_page(page) {
            self.log_viewer.filter_level = self.log_subscription.selected_filter_level();
            self.apply_log_subscription_level(next_sub_level, cx);
        } else {
            self.log_viewer.filter_level = self.log_subscription.selected_filter_level();
        }
        cx.notify();
    }

    pub fn switch_settings_sub_tab(&mut self, tab: SettingsSubTab, cx: &mut Context<Self>) {
        self.settings_sub_tab = tab;
        cx.notify();
    }

    pub fn switch_diag_sub_tab(&mut self, tab: SystemDiagSubTab, cx: &mut Context<Self>) {
        if let Some(next_sub_level) = self.log_subscription.switch_diag_sub_tab(tab) {
            self.log_viewer.filter_level = self.log_subscription.selected_filter_level();
            self.apply_log_subscription_level(next_sub_level, cx);
        } else {
            self.log_viewer.filter_level = self.log_subscription.selected_filter_level();
        }
        cx.notify();
    }

    pub fn select_log_level(&mut self, level: DiagnosticLogLevel, cx: &mut Context<Self>) {
        self.log_viewer.filter_level = level;
        if let Some(next_sub_level) = self.log_subscription.select_log_level(level) {
            self.apply_log_subscription_level(next_sub_level, cx);
        }
        cx.notify();
    }

    pub fn reset_log_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.log_viewer.reset_filters();
        self.log_search_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        if let Some(next_sub_level) = self.log_subscription.reset_filter() {
            self.apply_log_subscription_level(next_sub_level, cx);
        }
        cx.notify();
    }

    fn apply_log_subscription_level(
        &mut self,
        min_level: DiagnosticLogLevel,
        cx: &mut Context<Self>,
    ) {
        let ipc = self.ipc.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = ipc.set_log_level(min_level).await;
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    match result {
                        Ok(()) => {
                            view.log_subscription_notice = None;
                        }
                        Err(err) => {
                            let locale = view.current_locale();
                            let msg = i18n::control_client_error_message(locale, &err);
                            view.log_subscription_notice =
                                Some(i18n::format_log_level_switch_err(locale, &msg));
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // -------------------------------------------------------------------------
    // 设置即改即发 + 防抖下发 + 风险确认交互
    // -------------------------------------------------------------------------

    pub fn mutate_streaming_immediate<F>(&mut self, mutate: F, cx: &mut Context<Self>)
    where
        F: FnOnce(&mut pico_ipc::control::StreamingSettings),
    {
        if !self.service_status().allows_mutations() {
            return;
        }
        self.reconcile_settings_with_latest_ipc();
        match self.settings.apply_streaming_immediate(mutate) {
            Ok(Some(cmd)) => {
                let target = self.settings.draft_streaming.clone();
                self.dispatch_streaming_command(cmd, target, cx);
            }
            Ok(None) => {
                cx.notify();
            }
            Err(_) => {
                cx.notify();
            }
        }
    }

    pub fn mutate_policy_immediate<F>(&mut self, mutate: F, cx: &mut Context<Self>)
    where
        F: FnOnce(&mut EditableConnectPolicy),
    {
        if !self.service_status().allows_mutations() {
            return;
        }
        self.reconcile_settings_with_latest_ipc();
        if let Some(cmd) = self.settings.apply_policy_immediate(mutate) {
            let target = self.settings.draft_policy.clone();
            let write_id = self.settings.begin_tracked_write();
            cx.notify();

            let rx = self.ipc.enqueue_command(cmd);
            cx.spawn(async move |this, cx| {
                let result = rx.await.unwrap_or(Err(ControlClientError::Disconnected));
                let _ = this.update(cx, |view, cx| {
                    match result {
                        Ok(()) => {
                            view.settings
                                .finish_tracked_policy_write_ok(write_id, target);
                            view.reconcile_settings_with_latest_ipc();
                        }
                        Err(err) => {
                            let locale = view.current_locale();
                            let detail = i18n::control_client_error_message(locale, &err);
                            view.settings.finish_tracked_write_err(
                                write_id,
                                i18n::format_policy_update_err(locale, &detail),
                                true,
                            );
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        } else {
            cx.notify();
        }
    }

    /// 将 `ControlIpcClient` 已实时收到的最新后台快照按单字段合并入草稿（保留正在防抖与在途锁定的字段），
    /// 消除 `poll_task` 100ms 轮询间隔窗口内防抖到期或立即提交整份配置时对其他已更新字段的旧值覆盖。
    fn reconcile_settings_with_latest_ipc(&mut self) {
        if !self.service_status().is_online() || !self.ipc.link_status().is_connected() {
            return;
        }
        let latest = self.ipc.latest_state();
        let prev_draft = self.settings.draft_streaming.clone();
        self.settings.sync_from_daemon(&latest.state);
        if self.settings.draft_streaming != prev_draft {
            self.controls_need_sync = true;
        }
    }

    fn bind_debounced_slider_input(
        subscriptions: &mut Vec<Subscription>,
        (slider, input): (&Entity<SliderState>, &Entity<InputState>),
        window: &mut Window,
        cx: &mut Context<Self>,
        apply_from_slider: impl Fn(&mut Self, f32) -> Option<String> + 'static,
        apply_from_input: impl Fn(&mut Self, &str) -> Option<(f32, String)> + 'static,
        on_commit: Option<fn(&mut Self, &mut Context<Self>)>,
    ) {
        let input_for_slider = input.clone();
        subscriptions.push(cx.subscribe_in(
            slider,
            window,
            move |this, _, event: &SliderEvent, window, cx| {
                if this.syncing_controls {
                    return;
                }
                if !this.service_status().allows_mutations() {
                    this.controls_need_sync = true;
                    cx.notify();
                    return;
                }
                this.reconcile_settings_with_latest_ipc();
                let (val, released) = match event {
                    SliderEvent::Change(v) => (v.start(), false),
                    SliderEvent::Release(v) => (v.start(), true),
                };
                if let Some(formatted) = apply_from_slider(this, val) {
                    this.set_input_silently(&input_for_slider, formatted, window, cx);
                    this.schedule_debounced_streaming_send(cx);
                    if released && let Some(hook) = on_commit {
                        hook(this, cx);
                    }
                    cx.notify();
                }
            },
        ));
        let slider_for_input = slider.clone();
        let input_for_input = input.clone();
        subscriptions.push(cx.subscribe_in(
            input,
            window,
            move |this, state, event: &InputEvent, window, cx| {
                if this.syncing_controls
                    || !matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur)
                {
                    return;
                }
                if !this.service_status().allows_mutations() {
                    this.controls_need_sync = true;
                    cx.notify();
                    return;
                }
                this.reconcile_settings_with_latest_ipc();
                let raw = state.read(cx).value().trim().to_owned();
                if let Some((slider_val, formatted)) = apply_from_input(this, &raw) {
                    this.set_slider_silently(&slider_for_input, slider_val, window, cx);
                    this.set_input_silently(&input_for_input, formatted, window, cx);
                    this.schedule_debounced_streaming_send(cx);
                    if let Some(hook) = on_commit {
                        hook(this, cx);
                    }
                    cx.notify();
                }
            },
        ));
    }

    fn bind_debounced_pct_slider_input(
        subscriptions: &mut Vec<Subscription>,
        pair: (&Entity<SliderState>, &Entity<InputState>),
        window: &mut Window,
        cx: &mut Context<Self>,
        get_pct: fn(&SettingsFormState) -> u8,
        set_pct: fn(&mut SettingsFormState, u8) -> bool,
    ) {
        Self::bind_debounced_slider_input(
            subscriptions,
            pair,
            window,
            cx,
            move |this, val| {
                let pct = val.round().clamp(0.0, 100.0) as u8;
                set_pct(&mut this.settings, pct).then(|| pct.to_string())
            },
            move |this, raw| {
                let pct = raw
                    .parse::<f64>()
                    .map(|v| v.round().clamp(0.0, 100.0) as u8)
                    .unwrap_or_else(|_| get_pct(&this.settings));
                set_pct(&mut this.settings, pct).then(|| (f32::from(pct), pct.to_string()))
            },
            None,
        );
    }

    fn dispatch_streaming_command(
        &mut self,
        cmd: ControlCommand,
        applied: pico_ipc::control::StreamingSettings,
        cx: &mut Context<Self>,
    ) {
        let write_id = self.settings.begin_tracked_write();
        cx.notify();

        let rx = self.ipc.enqueue_command(cmd);
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or(Err(ControlClientError::Disconnected));
            let _ = this.update(cx, |view, cx| {
                match result {
                    Ok(()) => {
                        view.settings
                            .finish_tracked_streaming_write_ok(write_id, applied);
                        view.reconcile_settings_with_latest_ipc();
                    }
                    Err(err) => {
                        let locale = view.current_locale();
                        let detail = i18n::control_client_error_message(locale, &err);
                        view.settings.finish_tracked_write_err(
                            write_id,
                            i18n::format_settings_apply_err(locale, &detail),
                            true,
                        );
                        view.controls_need_sync = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn schedule_debounced_streaming_send(&mut self, cx: &mut Context<Self>) {
        if !self.service_status().allows_mutations() {
            return;
        }
        let seq = self.settings.schedule_debounced_streaming();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(SLIDER_DEBOUNCE_MS))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.settings.pending_debounce_seq != Some(seq) {
                    return;
                }
                view.reconcile_settings_with_latest_ipc();
                match view.settings.consume_debounced_streaming(seq) {
                    Ok(Some(cmd)) => {
                        let applied = view.settings.draft_streaming.clone();
                        view.dispatch_streaming_command(cmd, applied, cx);
                    }
                    Ok(None) | Err(_) => {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn schedule_bitrate_warning(&mut self, cx: &mut Context<Self>) {
        let seq = self.settings.schedule_bitrate_warning_check();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(BITRATE_WARNING_DELAY_MS))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.active_modal.is_open() {
                    return;
                }
                match view.settings.evaluate_bitrate_warning_if_latest(seq) {
                    BitrateWarningOutcome::None => {}
                    BitrateWarningOutcome::HighBitrate {
                        bitrate_mbps,
                        recommended_mbps,
                    } => {
                        view.active_modal = UiModalState::HighBitrateWarning {
                            bitrate_mbps,
                            recommended_mbps,
                        };
                        cx.notify();
                    }
                    BitrateWarningOutcome::UltraBitrate { bitrate_mbps } => {
                        view.active_modal = UiModalState::open_ultra_bitrate_warning(bitrate_mbps);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn request_select_game_resolution(
        &mut self,
        preset: VrResolutionPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.service_status().allows_mutations() {
            return;
        }
        self.reconcile_settings_with_latest_ipc();
        if self.settings.draft_streaming.game_resolution == preset {
            return;
        }
        if preset.is_high_quality_risk() {
            self.active_modal = UiModalState::HighQualityConfirm { target: preset };
            cx.notify();
        } else {
            self.confirm_high_quality_resolution(preset, window, cx);
        }
    }

    pub fn confirm_high_quality_resolution(
        &mut self,
        preset: VrResolutionPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_modal = UiModalState::None;
        self.mutate_streaming_immediate(
            |s| {
                s.set_game_resolution_and_clamp(preset);
            },
            cx,
        );
        self.sync_all_settings_controls(window, cx);
    }

    pub fn select_game_codec(
        &mut self,
        codec: VrCodecPreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.service_status().allows_mutations() {
            return;
        }
        self.reconcile_settings_with_latest_ipc();
        if self.settings.draft_streaming.game_codec == codec {
            return;
        }
        self.mutate_streaming_immediate(
            |s| {
                s.set_game_codec_and_clamp(codec);
            },
            cx,
        );
        self.sync_all_settings_controls(window, cx);
    }

    pub fn select_game_color_mode(
        &mut self,
        mode: ColorMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.service_status().allows_mutations() {
            return;
        }
        self.mutate_streaming_immediate(
            |s| {
                s.game_color_mode = mode;
                if mode == ColorMode::None {
                    s.game_gamma_ui = pico_ipc::control::COLOR_MODE_NONE_LINKED_UI_GAMMA;
                }
            },
            cx,
        );
        self.sync_all_settings_controls(window, cx);
    }

    pub fn toggle_vst_chroma_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.mutate_streaming_immediate(
            |s| match &mut s.vst_chroma_key {
                Some(chroma) => chroma.enabled = enabled,
                None => {
                    s.vst_chroma_key = Some(pico_ipc::control::VstChromaKey {
                        enabled,
                        ..pico_ipc::control::VstChromaKey::default()
                    });
                }
            },
            cx,
        );
    }

    pub fn select_vst_quick_swatch(
        &mut self,
        key_color: [f64; 3],
        transparency: f64,
        cx: &mut Context<Self>,
    ) {
        self.mutate_streaming_immediate(
            |s| {
                let chroma =
                    s.vst_chroma_key
                        .get_or_insert_with(|| pico_ipc::control::VstChromaKey {
                            enabled: true,
                            ..pico_ipc::control::VstChromaKey::default()
                        });
                chroma.enabled = true;
                chroma.key_color = key_color;
                chroma.transparency = transparency.clamp(0.0, 1.0);
            },
            cx,
        );
    }

    pub fn open_vst_color_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reconcile_settings_with_latest_ipc();
        let session =
            VstColorPickerSession::open(self.settings.draft_streaming.vst_chroma_key.as_ref());
        self.vst_dragging_track = None;
        self.active_modal = UiModalState::VstColorPicker(Box::new(session));
        self.sync_vst_picker_controls(window, cx);
        cx.notify();
    }

    pub fn vst_picker_start_track_drag(
        &mut self,
        track: VstTrackDrag,
        x: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.vst_dragging_track = Some(track);
        self.vst_picker_drag_track(x, window, cx);
    }

    pub fn vst_picker_drag_track(
        &mut self,
        x: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.vst_dragging_track {
            Some(VstTrackDrag::Hue) => self.vst_picker_set_hue_from_x(x, window, cx),
            Some(VstTrackDrag::Transparency) => {
                self.vst_picker_set_transparency_from_x(x, window, cx);
            }
            None => {}
        }
    }

    pub fn vst_picker_stop_track_drag(&mut self) {
        self.vst_dragging_track = None;
    }

    fn vst_picker_set_hue_from_x(
        &mut self,
        x: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bounds = self.vst_hue_track_bounds.get();
        let width: f32 = bounds.size.width.into();
        if width <= f32::EPSILON {
            return;
        }
        let ratio = normalize_track_ratio(x.into(), bounds.origin.x.into(), width);
        let hue = track_ratio_to_hue_deg(ratio);
        if let UiModalState::VstColorPicker(session) = &mut self.active_modal {
            session.set_hue(hue);
            self.sync_vst_picker_inputs(window, cx);
            cx.notify();
        }
    }

    fn vst_picker_set_transparency_from_x(
        &mut self,
        x: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bounds = self.vst_transparency_track_bounds.get();
        let width: f32 = bounds.size.width.into();
        if width <= f32::EPSILON {
            return;
        }
        let ratio = normalize_track_ratio(x.into(), bounds.origin.x.into(), width);
        let pct = track_ratio_to_transparency_pct(ratio);
        if let UiModalState::VstColorPicker(session) = &mut self.active_modal {
            session.set_transparency_pct(pct);
            self.sync_vst_picker_inputs(window, cx);
            cx.notify();
        }
    }

    pub fn vst_picker_select_sv(
        &mut self,
        sat: f32,
        val: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let UiModalState::VstColorPicker(session) = &mut self.active_modal {
            session.set_sv(sat, val);
            self.sync_vst_picker_inputs(window, cx);
            cx.notify();
        }
    }

    pub fn vst_picker_select_swatch(
        &mut self,
        key_color: [f64; 3],
        transparency: f64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let UiModalState::VstColorPicker(session) = &mut self.active_modal {
            session.select_swatch(key_color, transparency);
            self.sync_vst_picker_controls(window, cx);
            cx.notify();
        }
    }

    pub fn confirm_vst_color_picker(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let committed = match &self.active_modal {
            UiModalState::VstColorPicker(session) => session.confirm_commit(),
            _ => return,
        };
        match committed {
            Ok(chroma) => {
                self.vst_dragging_track = None;
                self.active_modal = UiModalState::None;
                self.mutate_streaming_immediate(
                    |s| {
                        s.vst_chroma_key = Some(chroma);
                    },
                    cx,
                );
            }
            Err(err) => {
                let locale = self.current_locale();
                self.settings.validation_error = Some(i18n::format_vst_param_invalid(locale, &err));
                cx.notify();
            }
        }
    }

    pub fn cancel_vst_color_picker(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let UiModalState::VstColorPicker(session) = &self.active_modal {
            let restored = session.cancel_rollback();
            self.settings.draft_streaming.vst_chroma_key = restored;
            self.vst_dragging_track = None;
            self.active_modal = UiModalState::None;
            cx.notify();
        }
    }

    pub fn request_toggle_developer_mode(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if !self.service_status().allows_mutations() {
            return;
        }
        self.reconcile_settings_with_latest_ipc();
        if enabled && !self.settings.draft_streaming.developer_mode {
            self.active_modal = UiModalState::DeveloperModeConfirm;
            cx.notify();
        } else {
            self.mutate_streaming_immediate(
                |s| {
                    s.developer_mode = false;
                },
                cx,
            );
        }
    }

    pub fn confirm_enable_developer_mode(&mut self, cx: &mut Context<Self>) {
        self.active_modal = UiModalState::None;
        self.mutate_streaming_immediate(
            |s| {
                s.developer_mode = true;
            },
            cx,
        );
    }

    pub fn confirm_reset_game_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active_modal = UiModalState::None;
        if !self.service_status().allows_mutations() {
            cx.notify();
            return;
        }
        self.mutate_streaming_immediate(|s| s.reset_game_display_defaults(), cx);
        self.sync_all_settings_controls(window, cx);
    }

    pub fn confirm_reset_audio_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active_modal = UiModalState::None;
        if !self.service_status().allows_mutations() {
            cx.notify();
            return;
        }
        self.mutate_streaming_immediate(|s| s.reset_audio_defaults(), cx);
        self.sync_all_settings_controls(window, cx);
    }

    pub fn current_language_pref(&self) -> UiLanguagePreference {
        self.pending_ui_language
            .unwrap_or(self.snapshot.state.ui_language)
    }

    pub fn current_locale(&self) -> UiLocale {
        self.current_language_pref().resolve_system()
    }

    fn apply_locale_chrome(
        &mut self,
        locale: UiLocale,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.applied_chrome_locale = locale;
        window.set_window_title(tr(locale, TextKey::AppTitle));
        self.manual_ip_input.update(cx, |input, cx| {
            input.set_placeholder(tr(locale, TextKey::ManualIpPlaceholder), window, cx);
        });
        self.log_search_input.update(cx, |input, cx| {
            input.set_placeholder(tr(locale, TextKey::LogSearchPlaceholder), window, cx);
        });
    }

    fn dispatch_set_ui_language(&mut self, pref: UiLanguagePreference, cx: &mut Context<Self>) {
        self.ui_language_req_seq = self.ui_language_req_seq.wrapping_add(1);
        let req_seq = self.ui_language_req_seq;
        self.ui_language_in_flight = true;

        let ipc = self.ipc.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = ipc.set_ui_language(pref).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    if view.ui_language_req_seq != req_seq {
                        return;
                    }
                    view.ui_language_in_flight = false;
                    match result {
                        Ok(()) => {
                            if view.snapshot.state.ui_language == pref {
                                view.pending_ui_language = None;
                            }
                        }
                        Err(err) => {
                            view.pending_ui_language = None;
                            view.ui_language_pending_offline_sync = false;
                            let locale = view.current_locale();
                            let detail = i18n::control_client_error_message(locale, &err);
                            view.toast = Some(ToastNotification::error(
                                i18n::format_save_language_pref_err(locale, &detail),
                                MonotonicNs::now(),
                            ));
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn set_ui_language_pref(
        &mut self,
        pref: UiLanguagePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_ui_language = Some(pref);
        let locale = self.current_locale();
        self.apply_locale_chrome(locale, window, cx);

        if self.link_status.is_connected() {
            self.ui_language_pending_offline_sync = false;
            if self.snapshot.state.ui_language == pref && !self.ui_language_in_flight {
                self.pending_ui_language = None;
            } else {
                self.dispatch_set_ui_language(pref, cx);
            }
        } else {
            self.ui_language_pending_offline_sync = true;
            self.ui_language_in_flight = false;
        }
        cx.notify();
    }

    pub fn set_close_to_tray_pref(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if let Err(err) = self.gui_prefs.set_close_to_tray(enabled) {
            let locale = self.current_locale();
            self.toast = Some(ToastNotification::error(
                i18n::format_save_tray_pref_err(locale, &err.to_string()),
                MonotonicNs::now(),
            ));
        }
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // OpenXR 运行时切换（日常由「设置 -> 实验室」触发，异常失步时供诊断卡片重写修复复用）
    // -------------------------------------------------------------------------

    pub fn request_switch_openxr_runtime_choice(
        &mut self,
        choice: OpenXrRuntimeChoice,
        cx: &mut Context<Self>,
    ) {
        if self.runtime_switch_in_flight || !self.service_status().allows_mutations() {
            return;
        }
        let oxr = &self.snapshot.state.openxr_runtime;
        if oxr.is_choice_disabled(choice) || oxr.is_choice_unchanged(choice) {
            return;
        }
        let activate_pico = choice == OpenXrRuntimeChoice::OpenXr;
        self.runtime_switch_in_flight = true;
        cx.notify();

        let ipc = self.ipc.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = ipc.set_system_openxr_runtime(activate_pico).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    view.runtime_switch_in_flight = false;
                    if let Err(err) = result {
                        let locale = view.current_locale();
                        let detail = i18n::control_client_error_message(locale, &err);
                        view.active_modal = UiModalState::OpenXrSwitchFailed { detail };
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // -------------------------------------------------------------------------
    // 后台服务启停、手动拨号、断开、无线 30s 确认
    // -------------------------------------------------------------------------

    pub fn maybe_autostart_agent(&mut self, cx: &mut Context<Self>) -> bool {
        if self.agent_control.take_startup_autostart(&self.link_status) {
            self.trigger_start_agent(cx);
            true
        } else {
            false
        }
    }

    pub fn trigger_start_agent(&mut self, cx: &mut Context<Self>) {
        if !self.agent_control.begin_start(&self.link_status) {
            return;
        }
        cx.notify();

        let ipc = self.ipc.clone();
        let runtime_paths = self.runtime_paths.clone();
        let locale = self.current_locale();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = launch_agent_and_wait(&runtime_paths, &ipc, DEFAULT_AGENT_STARTUP_TIMEOUT)
                .await
                .map(|_| ())
                .map_err(|err| err.user_message_for_locale(locale));
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    view.agent_control.finish_start(result, &view.link_status);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn trigger_stop_agent(&mut self, cx: &mut Context<Self>) {
        match self
            .agent_control
            .request_stop(&self.link_status, &self.snapshot.state)
        {
            StopRequestOutcome::Ignored => {}
            StopRequestOutcome::NeedsConfirmation => {
                if let Some(risk) = self.agent_control.pending_stop_confirm() {
                    self.active_modal = UiModalState::StopAgentConfirm(risk.clone());
                }
                cx.notify();
            }
            StopRequestOutcome::ProceedImmediately => {
                cx.notify();
                self.execute_stop_agent(cx);
            }
        }
    }

    pub fn confirm_stop_agent(&mut self, cx: &mut Context<Self>) {
        self.active_modal = UiModalState::None;
        if !self.agent_control.confirm_stop(&self.link_status) {
            cx.notify();
            return;
        }
        cx.notify();
        self.execute_stop_agent(cx);
    }

    pub fn cancel_stop_agent_confirm(&mut self, cx: &mut Context<Self>) {
        self.agent_control.cancel_stop_confirm();
        if matches!(self.active_modal, UiModalState::StopAgentConfirm(_)) {
            self.active_modal = UiModalState::None;
        }
        cx.notify();
    }

    fn execute_stop_agent(&mut self, cx: &mut Context<Self>) {
        let ipc = self.ipc.clone();
        let locale = self.current_locale();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let outcome = match ipc.shutdown_agent().await {
                Ok(()) => {
                    let mut link_rx = ipc.link_receiver();
                    let wait_offline =
                        tokio::time::timeout(STOP_AGENT_DISCONNECT_WAIT_TIMEOUT, async move {
                            while link_rx.borrow().is_connected() {
                                if link_rx.changed().await.is_err() {
                                    break;
                                }
                            }
                        })
                        .await;
                    match wait_offline {
                        Ok(()) => StopAgentAsyncOutcome::Command(Ok(())),
                        Err(_) => StopAgentAsyncOutcome::WaitTimeout,
                    }
                }
                Err(ControlClientError::Disconnected | ControlClientError::Offline) => {
                    StopAgentAsyncOutcome::Command(Err(StopCommandFailure::ExpectedDisconnect))
                }
                Err(err) => {
                    let detail = i18n::control_client_error_message(locale, &err);
                    StopAgentAsyncOutcome::Command(Err(StopCommandFailure::Error(
                        i18n::format_stop_agent_err(locale, &detail),
                    )))
                }
            };
            let _ = tx.send(outcome);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(outcome) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    match outcome {
                        StopAgentAsyncOutcome::Command(res) => {
                            view.agent_control
                                .finish_stop_command(res, &view.link_status);
                        }
                        StopAgentAsyncOutcome::WaitTimeout => {
                            view.agent_control
                                .finish_stop_wait_timeout(&view.link_status);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn fill_manual_ip_target(
        &mut self,
        target: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.manual_connect.input = target.to_owned();
        self.manual_connect.validation_error = None;
        self.manual_ip_input.update(cx, |input, cx| {
            input.set_value(target, window, cx);
        });
        cx.notify();
    }

    pub fn submit_manual_ip_probe(&mut self, cx: &mut Context<Self>) {
        if self.manual_connect.in_flight {
            return;
        }
        let raw = self.manual_ip_input.read(cx).value().to_string();
        self.manual_connect.input = raw.clone();

        let locale = self.current_locale();
        let parsed = match validate_manual_ipv4_target_for_locale(&raw, locale) {
            Ok(target) => target,
            Err(err) => {
                self.manual_connect.validation_error = Some(err);
                self.manual_connect.feedback = None;
                cx.notify();
                return;
            }
        };

        self.manual_connect.validation_error = None;
        self.manual_connect.feedback = None;
        self.manual_connect.in_flight = true;
        cx.notify();

        let ipc = self.ipc.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let peer_ip = parsed.peer_ip.clone();
        let peer_port = parsed.peer_port;
        rt.spawn(async move {
            let res = ipc.connect_manual_peer(peer_ip, peer_port).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    view.manual_connect.in_flight = false;
                    let locale = view.current_locale();
                    match result {
                        Ok(()) => {
                            view.manual_connect.feedback =
                                Some(Ok(i18n::format_manual_probe_sent(locale, &parsed.peer_ip)));
                        }
                        Err(err) => {
                            let detail = i18n::control_client_error_message(locale, &err);
                            view.manual_connect.feedback =
                                Some(Err(i18n::format_manual_probe_err(locale, &detail)));
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn trigger_disconnect(&mut self, cx: &mut Context<Self>) {
        if self.disconnect_in_flight {
            return;
        }
        self.disconnect_in_flight = true;
        self.disconnect_feedback = None;
        cx.notify();

        let ipc = self.ipc.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = ipc
                .send_command(ControlCommand::DisconnectActiveSession)
                .await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    view.disconnect_in_flight = false;
                    let locale = view.current_locale();
                    view.disconnect_feedback = Some(match result {
                        Ok(()) => Ok(tr(locale, TextKey::DisconnectSentNotice).to_owned()),
                        Err(err) => {
                            let detail = i18n::control_client_error_message(locale, &err);
                            let msg = i18n::format_disconnect_err(locale, &detail);
                            view.toast =
                                Some(ToastNotification::error(msg.clone(), MonotonicNs::now()));
                            Err(msg)
                        }
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn submit_wireless_decision(
        &mut self,
        cmd: ControlCommand,
        accept: bool,
        cx: &mut Context<Self>,
    ) {
        if self.wireless_confirm_in_flight {
            return;
        }
        self.wireless_confirm_in_flight = true;
        self.wireless_confirm_error = None;
        cx.notify();

        let ipc = self.ipc.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = ipc.send_command(cmd).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    view.wireless_confirm_in_flight = false;
                    if let Err(err) = result {
                        let locale = view.current_locale();
                        let detail = i18n::control_client_error_message(locale, &err);
                        view.wireless_confirm_error = Some(
                            i18n::format_wireless_confirm_action_err(locale, accept, &detail),
                        );
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // -------------------------------------------------------------------------
    // 弹窗、日志导出、本地文档与窗口关闭策略
    // -------------------------------------------------------------------------

    pub fn open_modal(&mut self, modal: UiModalState, cx: &mut Context<Self>) {
        self.active_modal = modal;
        cx.notify();
    }

    pub fn dismiss_modal(&mut self, cx: &mut Context<Self>) {
        self.vst_dragging_track = None;
        self.active_modal = UiModalState::None;
        cx.notify();
    }

    /// 处理顶层 `Esc` 按键：按现有状态机关闭可取消弹窗，保留无线接入 30 秒确认与超高码率 3 秒倒计时锁定保护。
    pub fn handle_escape_key(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if matches!(
            self.snapshot.state.connection_state,
            ConnectionStateView::AwaitingWirelessConfirm(_)
        ) {
            return false;
        }
        match &self.active_modal {
            UiModalState::None => false,
            UiModalState::VstColorPicker(_) => {
                self.cancel_vst_color_picker(window, cx);
                window.focus(&self.root_focus_handle, cx);
                true
            }
            UiModalState::StopAgentConfirm(_) => {
                self.cancel_stop_agent_confirm(cx);
                window.focus(&self.root_focus_handle, cx);
                true
            }
            UiModalState::UltraBitrateWarning { .. } => {
                if self.active_modal.can_confirm_ultra_bitrate() {
                    self.dismiss_modal(cx);
                    window.focus(&self.root_focus_handle, cx);
                }
                true
            }
            _ => {
                self.dismiss_modal(cx);
                window.focus(&self.root_focus_handle, cx);
                true
            }
        }
    }

    pub fn open_local_ip_list_modal(&mut self, cx: &mut Context<Self>) {
        self.local_interfaces = enumerate_local_ipv4_interfaces();
        self.active_modal = UiModalState::LocalIpList;
        cx.notify();
    }

    pub fn open_local_docs_dir(&mut self, cx: &mut Context<Self>) {
        let locale = self.current_locale();
        let Some(dir) = resolve_local_docs_dir() else {
            self.toast = Some(ToastNotification::error(
                tr(locale, TextKey::DocsDirNotFoundToast),
                MonotonicNs::now(),
            ));
            cx.notify();
            return;
        };
        let path_str = dir.display().to_string();
        match std::process::Command::new("xdg-open").arg(&dir).spawn() {
            Ok(_) => {
                self.toast = Some(ToastNotification::success(
                    i18n::format_docs_dir_opened_toast(locale, &path_str),
                    MonotonicNs::now(),
                ));
            }
            Err(err) => {
                self.toast = Some(ToastNotification::error(
                    i18n::format_docs_dir_open_err_toast(locale, &path_str, &err.to_string()),
                    MonotonicNs::now(),
                ));
            }
        }
        cx.notify();
    }

    pub fn trigger_export_local_logs(&mut self, cx: &mut Context<Self>) {
        if self.log_export_in_flight {
            return;
        }
        self.log_export_in_flight = true;
        cx.notify();

        let daemon_state = self.snapshot.state.clone();
        let logs_snapshot = self.log_viewer.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn_blocking(move || {
            let res = export_local_diagnostic_logs(&daemon_state, &logs_snapshot, None);
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    view.log_export_in_flight = false;
                    let now = MonotonicNs::now();
                    let locale = view.current_locale();
                    view.toast = Some(match result {
                        Ok(out_path) => ToastNotification::success(
                            i18n::format_log_exported_toast(
                                locale,
                                &out_path.display().to_string(),
                            ),
                            now,
                        ),
                        Err(err) => ToastNotification::error(
                            i18n::format_log_export_err_toast(locale, &err),
                            now,
                        ),
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// 点击右上角关闭按钮或收到窗口关闭请求时，按托盘策略与活跃会话状态执行关闭路由。
    pub fn request_window_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.handle_window_should_close(window, cx) {
            window.remove_window();
        }
    }

    /// 供 `window.on_window_should_close` 调用：返回 `true` 允许立即关闭窗口，`false` 表示已拦截并弹出询问/确认窗。
    pub fn handle_window_should_close(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.allow_close_now.load(Ordering::Acquire) {
            return true;
        }
        let decision = decide_window_close_action(
            self.gui_prefs.prefs().close_to_tray,
            self.service_status().is_online(),
            &self.snapshot.state,
        );
        match decision {
            CloseWindowDecision::AskTrayPreference => {
                self.active_modal = UiModalState::CloseTrayAsk;
                cx.notify();
                false
            }
            CloseWindowDecision::DetachToTray | CloseWindowDecision::QuitImmediately => {
                self.allow_close_now.store(true, Ordering::Release);
                true
            }
            CloseWindowDecision::ConfirmStreamingQuit(risk) => {
                self.active_modal = UiModalState::StreamingQuitConfirm(risk);
                cx.notify();
                false
            }
            CloseWindowDecision::ShutdownAgentAndQuit => {
                self.shutdown_agent_and_allow_close();
                true
            }
        }
    }

    pub fn choose_close_tray_policy(
        &mut self,
        minimize_to_tray: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = self.gui_prefs.set_close_to_tray(minimize_to_tray);
        self.active_modal = UiModalState::None;
        let decision = decide_window_close_action(
            Some(minimize_to_tray),
            self.service_status().is_online(),
            &self.snapshot.state,
        );
        match decision {
            CloseWindowDecision::DetachToTray | CloseWindowDecision::QuitImmediately => {
                self.allow_close_now.store(true, Ordering::Release);
                window.remove_window();
            }
            CloseWindowDecision::ConfirmStreamingQuit(risk) => {
                self.active_modal = UiModalState::StreamingQuitConfirm(risk);
                cx.notify();
            }
            CloseWindowDecision::ShutdownAgentAndQuit => {
                self.shutdown_agent_and_allow_close();
                window.remove_window();
            }
            CloseWindowDecision::AskTrayPreference => {}
        }
    }

    pub fn confirm_shutdown_and_quit(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        self.active_modal = UiModalState::None;
        self.shutdown_agent_and_allow_close();
        window.remove_window();
    }

    fn shutdown_agent_and_allow_close(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
        self.allow_close_now.store(true, Ordering::Release);
        let _ = blocking_shutdown_agent_with_timeout(
            &self.tokio_rt,
            &self.ipc,
            Duration::from_millis(600),
        );
    }

    // -------------------------------------------------------------------------
    // 主界面布局渲染（左 272px 固定栏 + 右弹性主区 + 顶栏 + 底部 Toast + 顶层弹窗）
    // -------------------------------------------------------------------------

    fn render_sidebar(
        &self,
        p: &NativePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let locale = self.current_locale();
        let current = self.log_subscription.current_page();
        let version = format!("V{}", env!("CARGO_PKG_VERSION"));
        let guest_tooltip = tr(locale, TextKey::GuestModeTooltip);

        v_flex()
            .w(px(SIDEBAR_WIDTH_PX))
            .flex_shrink_0()
            .h_full()
            .justify_between()
            .bg(p.sidebar_bg)
            .border_r_1()
            .border_color(p.divider)
            .child(
                v_flex()
                    // 顶部 96px 品牌区（pad 0 24px，支持鼠标按住拖拽窗口）
                    .child(
                        v_flex()
                            .id("sidebar-drag-brand")
                            .h(px(96.))
                            .px(px(24.))
                            .justify_center()
                            .gap(px(2.))
                            .on_mouse_down(MouseButton::Left, |_, window, _| {
                                window.start_window_move();
                            })
                            .child(
                                div()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.text_primary)
                                    .child(tr(locale, TextKey::AppTitle)),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.text_tertiary)
                                    .child(version),
                            ),
                    )
                    // 导航菜单：原生 3 项 + 1px 分隔线（上下 12px 留白）+ 1 项「系统与诊断」
                    .child(
                        v_flex()
                            .px(px(24.))
                            .gap(px(4.))
                            .children(NavPage::PRIMARY_NATIVE.into_iter().map(|page| {
                                self.render_sidebar_nav_item(page, current == page, locale, p, cx)
                            }))
                            .child(div().w_full().h(px(1.)).my(px(12.)).bg(p.divider))
                            .children(NavPage::LINUX_EXTENSIONS.into_iter().map(|page| {
                                self.render_sidebar_nav_item(page, current == page, locale, p, cx)
                            })),
                    ),
            )
            // 底部免登录访客栏（24×24 几何头像 + 访客模式文案 + 悬停安全说明 Tooltip）
            .child(
                div().px(px(24.)).pb(px(20.)).pt(px(12.)).child(
                    h_flex()
                        .id("sidebar-guest-bar")
                        .w(px(SIDEBAR_NAV_ITEM_WIDTH_PX))
                        .h(px(44.))
                        .px(px(12.))
                        .gap(px(10.))
                        .items_center()
                        .rounded(px(12.))
                        .hover(|style| style.bg(p.nav_hover_bg))
                        .tooltip(move |window, cx| Tooltip::new(guest_tooltip).build(window, cx))
                        .child(
                            Icon::default()
                                .data(GUEST_AVATAR_SVG)
                                .size(px(24.))
                                .text_color(p.text_secondary),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_secondary)
                                .truncate()
                                .child(tr(locale, TextKey::GuestModeLabel)),
                        ),
                ),
            )
    }

    fn render_sidebar_nav_item(
        &self,
        page: NavPage,
        active: bool,
        locale: UiLocale,
        p: &NativePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let icon = match page {
            NavPage::Device => IconName::Network,
            NavPage::Settings => IconName::Settings,
            NavPage::Support => IconName::Info,
            NavPage::SystemDiag => IconName::SquareTerminal,
        };
        let bg = if active {
            p.nav_active_bg
        } else {
            gpui_kit::transparent_black()
        };
        let fg = if active {
            p.text_primary
        } else {
            p.text_secondary
        };

        h_flex()
            .id(("nav-pill", page as usize))
            .w(px(SIDEBAR_NAV_ITEM_WIDTH_PX))
            .h(px(SIDEBAR_NAV_ITEM_HEIGHT_PX))
            .px(px(16.))
            .gap(px(12.))
            .items_center()
            .rounded(px(24.))
            .cursor_pointer()
            .bg(bg)
            .hover({
                let hover_bg = if active {
                    p.nav_active_bg
                } else {
                    p.nav_hover_bg
                };
                move |style| style.bg(hover_bg)
            })
            .on_click(cx.listener(move |view, _, _, cx| {
                view.switch_page(page, cx);
            }))
            .child(Icon::new(icon).size(px(18.)).text_color(fg))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_nowrap()
                    .truncate()
                    .text_size(px(14.))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(fg)
                    .child(page.title_for_locale(locale)),
            )
    }

    fn render_topbar(&self, p: &NativePalette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let locale = self.current_locale();
        h_flex()
            .w_full()
            .h(px(TOPBAR_HEIGHT_PX))
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .pl(px(10.))
            .pr(px(12.))
            // 左侧空白拖拽区
            .child(
                div()
                    .id("topbar-drag-region")
                    .flex_1()
                    .h_full()
                    .on_mouse_down(MouseButton::Left, |_, window, _| {
                        window.start_window_move();
                    }),
            )
            // 右上角仅「最小化」与「关闭」两个窗口按钮（32×24px，无最大化按钮）
            .child(
                h_flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        Button::new("win-btn-minimize")
                            .ghost()
                            .xsmall()
                            .w(px(32.))
                            .h(px(24.))
                            .rounded(px(6.))
                            .tooltip(tr(locale, TextKey::TooltipMinimize))
                            .icon(
                                Icon::default()
                                    .data(WINDOW_MINIMIZE_SVG)
                                    .size(px(14.))
                                    .text_color(p.text_secondary),
                            )
                            .on_click(|_, window, _| {
                                window.minimize_window();
                            }),
                    )
                    .child(
                        Button::new("win-btn-close")
                            .ghost()
                            .xsmall()
                            .w(px(32.))
                            .h(px(24.))
                            .rounded(px(6.))
                            .tooltip(tr(locale, TextKey::TooltipClose))
                            .icon(
                                Icon::default()
                                    .data(WINDOW_CLOSE_SVG)
                                    .size(px(14.))
                                    .text_color(p.text_secondary),
                            )
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.request_window_close(window, cx);
                            })),
                    ),
            )
    }

    fn render_toast(&self, p: &NativePalette) -> Option<impl IntoElement + use<>> {
        let toast = self.toast.as_ref()?;
        let (bg, fg, border) = if toast.is_error {
            (p.toast_err_bg, p.toast_err_fg, p.toast_err_border)
        } else {
            (p.toast_ok_bg, p.toast_ok_fg, p.toast_ok_border)
        };
        let msg = toast.message.clone();
        Some(
            div()
                .absolute()
                .bottom(px(20.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .max_w(px(560.))
                        .px(px(16.))
                        .py(px(9.))
                        .rounded(px(10.))
                        .bg(bg)
                        .border_1()
                        .border_color(border.opacity(0.45))
                        .shadow_md()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .child(msg),
                ),
        )
    }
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
