use std::time::Duration;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::*;
use pico_ipc::control::{ColorMode, ControlCommand, VrCodecPreference, VrResolutionPreset};

use crate::i18n;
use crate::ipc_client::ControlClientError;
use crate::state::{
    BITRATE_WARNING_DELAY_MS, BitrateWarningOutcome, EditableConnectPolicy, SLIDER_DEBOUNCE_MS,
    SettingsFormState, UiModalState, VstColorPickerSession,
};
use crate::ui::vst_color_picker::{
    normalize_track_ratio, track_ratio_to_hue_deg, track_ratio_to_transparency_pct,
};
use crate::ui::{ControlPanelView, VstTrackDrag};

impl ControlPanelView {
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
    pub(super) fn reconcile_settings_with_latest_ipc(&mut self) {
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

    pub(super) fn bind_debounced_slider_input(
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

    pub(super) fn bind_debounced_pct_slider_input(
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
}
