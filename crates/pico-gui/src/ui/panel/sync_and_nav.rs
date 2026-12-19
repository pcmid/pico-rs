use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::input::InputState;
use gpui_kit::component::slider::{SliderState, SliderValue};
use gpui_kit::*;
use pico_ipc::control::{
    ConnectionStateView, DiagnosticLogLevel, MIN_VR_BITRATE_MBPS, max_vr_bitrate_mbps,
};
use pico_ipc::time::MonotonicNs;
use tokio::sync::mpsc;

use crate::i18n;
use crate::ipc_client::{ControlIpcHandle, ControlLinkStatus, LogBatchEvent};
use crate::state::{
    AgentServiceStatus, NavPage, SettingsSubTab, SystemDiagSubTab, UiModalState,
    WirelessConfirmModalView, enumerate_local_ipv4_interfaces,
    should_clear_log_subscription_notice_on_reconnect,
};
use crate::ui::ControlPanelView;

impl ControlPanelView {
    pub(super) fn spawn_poll_task(
        ipc: &ControlIpcHandle,
        mut log_rx: mpsc::Receiver<LogBatchEvent>,
        cx: &mut Context<Self>,
    ) -> (ControlLinkStatus, Task<()>) {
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

        (initial_link, poll_task)
    }

    pub(super) fn set_slider_silently(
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

    pub(super) fn set_input_silently(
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

    pub(in crate::ui) fn sync_all_settings_controls(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    pub(super) fn sync_vst_picker_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(super) fn sync_vst_picker_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
}
