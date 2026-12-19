use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use gpui_kit::component::VirtualListScrollHandle;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::*;
use pico_ipc::control::{MIN_VR_BITRATE_MBPS, max_vr_bitrate_mbps};
use pico_ipc::runtime_dir::RuntimePaths;
use tokio::sync::mpsc;

use crate::i18n::{TextKey, tr};
use crate::ipc_client::{ControlIpcHandle, LogBatchEvent};
use crate::prefs::GuiPreferencesStore;
use crate::state::{
    AgentControlState, LogSubscriptionController, LogViewerState, ManualIpConnectState,
    SettingsFormState, SettingsSubTab, UiModalState, enumerate_local_ipv4_interfaces,
    is_active_session_dp_vr,
};
use crate::ui::ControlPanelView;

impl ControlPanelView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ipc: ControlIpcHandle,
        log_rx: mpsc::Receiver<LogBatchEvent>,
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

        let (initial_link, poll_task) = Self::spawn_poll_task(&ipc, log_rx, cx);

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
}
