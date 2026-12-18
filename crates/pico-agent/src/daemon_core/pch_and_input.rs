use std::sync::Arc;
use std::time::Instant;

use pico_ipc::control::ActiveStreamingMode;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{
    InputDeviceEvent, InputDeviceType, MOUSE_MOVE_KEYCODE, MouseCursorStyleEvent, PchActiveEvent,
    PchRequestEvent,
};

use super::{
    DEFAULT_PCH_EXIT_COOLDOWN, DaemonCore, DesktopCursorStyleUpdate, MAX_PCH_HANDOVER_QUEUE_LEN,
};
use crate::connection_slot::ConnectionSlot;
use crate::cursor_style::{CursorObservation, CursorObserver, CursorStyleClassifier};
use crate::desktop_input::DisplayTargetGeometry;
use crate::host_input_capture::{
    DisplayRect, HostCaptureDeactivateReason, HostCursorPosition, HostInputCaptureEvent,
    HostInputCaptureTier,
};

impl DaemonCore {
    pub fn is_pch_control_engaged(&self) -> bool {
        self.authorized_session().is_some_and(|s| {
            s.pch_active || s.pch.requested_by_pc || s.pch.host_input_capture_active
        })
    }

    /// Returns `true` when the host `evdev` capture worker is ready and the current authorized
    /// session is not in VR 6DoF stereo mode.
    pub fn can_activate_pch(&self) -> bool {
        self.authorized_session()
            .is_some_and(|s| s.wireless.active_mode != ActiveStreamingMode::VrStereo)
            && self.host_input_capture.is_some()
            && self.host_input_capture_tier.is_some()
    }

    /// Returns `true` when passive read-only outer-edge sustained push monitoring should be
    /// enabled (State A during active desktop streaming only, never in VR stereo mode or State B).
    pub fn should_enable_edge_push(&self) -> bool {
        let Some(session) = self.authorized_session() else {
            return false;
        };
        if !self.can_activate_pch() || session.pch_active || session.pch.requested_by_pc {
            return false;
        }
        session.wireless.active_mode == ActiveStreamingMode::Desktop
            || session.has_active_video_stream()
    }

    /// Effective desktop video capture `paint_cursors` setting: `false` in State B (`PCHActive`)
    /// so the headset's unified 3D cursor has zero video ghosting; restored to configured default
    /// (`true`) immediately on returning to State A.
    pub fn effective_desktop_paint_cursors(&self) -> bool {
        if self.authorized_session().is_some_and(|s| s.pch_active) {
            false
        } else {
            self.desktop_capture_config.paint_cursors
        }
    }

    pub fn is_pch_in_desktop_window(&self) -> bool {
        self.authorized_session()
            .is_some_and(|s| s.pch.in_desktop_window)
    }

    pub fn pch_handover_queue_len(&self) -> usize {
        self.authorized_session()
            .map_or(0, |s| s.pch.handover_queue.len())
    }

    pub(super) fn apply_desktop_paint_cursors_to_workers(&self) {
        let paint = self.effective_desktop_paint_cursors();
        if let Some(session) = self.authorized_session() {
            for worker in session.wireless.desktop_workers.values() {
                worker.set_paint_cursors(paint);
            }
        }
    }

    pub(super) fn in_pch_exit_cooldown(&self) -> bool {
        self.authorized_session()
            .and_then(|s| s.pch.exit_cooldown_until)
            .is_some_and(|until| Instant::now() < until)
    }

    pub(super) fn clear_pch_runtime_flags(&mut self) {
        if let Some(session) = self.authorized_session_mut() {
            session.pch.requested_by_pc = false;
            session.pch.handover_requested_at = None;
            session.pch.handover_queue.clear();
            session.pch.in_desktop_window = false;
            session.pch.pending_kbd_forward_off_reset = false;
            session.pch.host_input_capture_active = false;
            session.pch_active = false;
            session.kbd_forward_on = false;
        }
    }

    pub(super) fn push_pch_handover_queue(&mut self, ev: InputDeviceEvent) {
        let Some(session) = self.authorized_session_mut() else {
            return;
        };
        let queue = &mut session.pch.handover_queue;
        if queue.len() >= MAX_PCH_HANDOVER_QUEUE_LEN {
            if let Some(motion_idx) = queue.iter().position(|queued| {
                queued.device_type == InputDeviceType::Mouse.as_i32()
                    && queued.keycode == MOUSE_MOVE_KEYCODE
            }) {
                queue.remove(motion_idx);
            } else {
                queue.pop_front();
            }
        }
        queue.push_back(ev);
    }

    pub(super) fn flush_pch_handover_queue(&mut self) {
        let drained: Vec<InputDeviceEvent> = match self.authorized_session_mut() {
            Some(session) => session.pch.handover_queue.drain(..).collect(),
            None => return,
        };
        for ev in drained {
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)));
        }
    }

    pub(super) fn enter_pch_state_b(&mut self, echo_show_cursor: Option<bool>) {
        let (already_active, kbd_forward) = match self.authorized_session() {
            Some(session) => (session.pch_active, session.kbd_forward_on),
            None => return,
        };
        if !already_active {
            self.desktop_input.release_all_pressed();
        }
        if let Some(session) = self.authorized_session_mut() {
            if !already_active {
                session.pch.in_desktop_window = false;
            }
            session.pch.host_input_capture_active = true;
            session.pch.requested_by_pc = false;
            session.pch.handover_requested_at = None;
            session.pch.pending_deactivate_notify = None;
            session.pch_active = true;
        }
        if let Some(capture) = &self.host_input_capture {
            capture.configure_edge_push(false);
            capture.enter_pch(kbd_forward);
        }
        self.apply_desktop_paint_cursors_to_workers();
        if let Some(show_cursor) = echo_show_cursor {
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
                PchActiveEvent {
                    active: true,
                    show_cursor,
                },
            )));
        }
        self.flush_pch_handover_queue();
        self.publish_state_snapshot();
    }

    pub(super) fn request_pch_handover_from_pc(&mut self, reason: &'static str) {
        if !self.can_activate_pch() || self.is_pch_control_engaged() {
            return;
        }
        let screen_id = self.resolve_pch_cursor_screen_object_id();
        if let Some(session) = self.authorized_session_mut() {
            session.pch.requested_by_pc = true;
            session.pch.handover_requested_at = Some(Instant::now());
            session.pch.handover_queue.clear();
            session.pch.pending_deactivate_notify = None;
            session.pch.last_screen_id = Some(screen_id);
        } else {
            return;
        }
        tracing::info!(
            reason,
            screen_id,
            timeout_ms = self.pch_handover_timeout.as_millis() as u64,
            "requesting PCH handover via PCHRequestEvent(enter); waiting for headset PCHActiveEvent(true)"
        );
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(
            PchRequestEvent::enter(screen_id, 0.5, 0.5),
        )));
        self.sync_host_input_capture_config();
    }

    pub(super) fn maybe_request_pch_for_km_only_session(&mut self) {
        let should_enter = match self.authorized_session() {
            Some(session) => {
                session.km_reverse_control_only
                    && !session.pch_active
                    && !session.pch.requested_by_pc
                    && !session.pch.auto_entered
            }
            None => false,
        };
        if !should_enter || !self.can_activate_pch() {
            return;
        }
        if let Some(session) = self.authorized_session_mut() {
            session.pch.auto_entered = true;
        }
        self.request_pch_handover_from_pc("km_reverse_control_only_session");
    }

    pub(super) fn exit_pch_to_local_desktop(
        &mut self,
        remote_initiated: bool,
        reason: HostCaptureDeactivateReason,
        notify_peer_if_pc_initiated: bool,
    ) {
        let was_capture_active = self
            .authorized_session()
            .is_some_and(|s| s.pch.host_input_capture_active);
        let was_engaged = self.is_pch_control_engaged();
        let is_authorized = matches!(self.connection, ConnectionSlot::Authorized { .. });
        self.clear_pch_runtime_flags();
        if let Some(session) = self.authorized_session_mut() {
            session.pch.exit_cooldown_until = Some(Instant::now() + DEFAULT_PCH_EXIT_COOLDOWN);
        }
        self.desktop_input.release_all_pressed();
        self.apply_desktop_paint_cursors_to_workers();

        if self.host_input_capture.is_some() {
            if was_capture_active {
                if let Some(session) = self.authorized_session_mut() {
                    session.pch.pending_deactivate_notify =
                        if is_authorized && notify_peer_if_pc_initiated {
                            Some(!remote_initiated)
                        } else {
                            None
                        };
                }
                if let Some(capture) = &self.host_input_capture {
                    capture.exit_pch(remote_initiated, reason);
                }
            } else {
                if let Some(session) = self.authorized_session_mut() {
                    session.pch.pending_deactivate_notify = None;
                }
                if let Some(capture) = &self.host_input_capture {
                    capture.exit_pch(remote_initiated, reason);
                }
                if is_authorized && was_engaged && notify_peer_if_pc_initiated {
                    self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(
                        InputDeviceEvent::keyboard_reset(),
                    )));
                    if !remote_initiated {
                        self.send_pch_request_exit(None, 0.5, 0.5);
                    }
                }
            }
            let edge_push = self.should_enable_edge_push();
            if let Some(capture) = &self.host_input_capture {
                capture.configure_edge_push(edge_push);
            }
        } else if is_authorized && was_engaged && notify_peer_if_pc_initiated {
            if let Some(session) = self.authorized_session_mut() {
                session.pch.pending_deactivate_notify = None;
            }
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(
                InputDeviceEvent::keyboard_reset(),
            )));
            if !remote_initiated {
                self.send_pch_request_exit(None, 0.5, 0.5);
            }
        }
        self.publish_state_snapshot();
    }

    pub fn next_pch_handover_deadline(&self) -> Option<Instant> {
        let session = self.authorized_session()?;
        if !session.pch.requested_by_pc || session.pch_active {
            return None;
        }
        session
            .pch
            .handover_requested_at
            .and_then(|at| at.checked_add(self.pch_handover_timeout))
    }

    pub fn check_pch_handover_timeout(&mut self) -> bool {
        let Some((requested_at, buffered_len)) = self.authorized_session().and_then(|session| {
            if session.pch.requested_by_pc && !session.pch_active {
                session
                    .pch
                    .handover_requested_at
                    .map(|at| (at, session.pch.handover_queue.len()))
            } else {
                None
            }
        }) else {
            if let Some(session) = self.authorized_session_mut() {
                session.pch.handover_requested_at = None;
            }
            return false;
        };
        let deadline = requested_at
            .checked_add(self.pch_handover_timeout)
            .unwrap_or(requested_at);
        let now = Instant::now();
        if now < deadline {
            return false;
        }
        let elapsed_ms = now.saturating_duration_since(requested_at).as_millis() as u64;
        let timeout_ms = self.pch_handover_timeout.as_millis() as u64;
        tracing::warn!(
            elapsed_ms,
            timeout_ms,
            buffered_events = buffered_len,
            "timed out waiting for headset PCHActiveEvent(active=true) confirmation; clearing handover queue, releasing evdev grab, and sending PCHRequestEvent(active=false)"
        );
        self.exit_pch_to_local_desktop(false, HostCaptureDeactivateReason::HandoverTimeout, true);
        true
    }

    pub fn sync_host_input_capture_config(&mut self) {
        let is_authorized = matches!(self.connection, ConnectionSlot::Authorized { .. });
        let in_vr = self
            .authorized_session()
            .is_some_and(|s| s.wireless.active_mode == ActiveStreamingMode::VrStereo);
        if (!is_authorized || in_vr) && self.is_pch_control_engaged() {
            self.exit_pch_to_local_desktop(
                false,
                if in_vr {
                    HostCaptureDeactivateReason::ModeDisabled
                } else {
                    HostCaptureDeactivateReason::SessionEnded
                },
                is_authorized,
            );
            return;
        }
        let edge_push = self.should_enable_edge_push();
        if let Some(capture) = &self.host_input_capture {
            capture.configure_edge_push(edge_push);
        }
    }

    pub(super) fn resolve_pch_cursor_screen_object_id_for_display(&self, display_id: &str) -> u64 {
        let trimmed = display_id.trim();
        let parse_nonzero = |id: &str| id.trim().parse::<u64>().ok().filter(|&v| v != 0);
        if !trimmed.is_empty() {
            if let Some(id) = parse_nonzero(trimmed) {
                return id;
            }
            if let Some(session) = self.authorized_session()
                && let Some(id) = session
                    .physical_displays
                    .iter()
                    .find(|d| d.connector_name == trimmed || d.display_name == trimmed)
                    .and_then(|d| parse_nonzero(&d.display_id))
            {
                return id;
            }
        }
        self.resolve_pch_cursor_screen_object_id()
    }

    pub(super) fn resolve_pch_cursor_screen_object_id(&self) -> u64 {
        let Some(session) = self.authorized_session() else {
            return 1;
        };
        let parse_nonzero = |id: &str| id.trim().parse::<u64>().ok().filter(|&v| v != 0);
        let is_streaming_id = |id: &str| {
            let trimmed = id.trim();
            session
                .active_streaming_displays
                .iter()
                .any(|active| active.trim() == trimmed)
        };
        if let Some(id) = session
            .physical_displays
            .iter()
            .filter(|d| d.main_display && is_streaming_id(&d.display_id))
            .find_map(|d| parse_nonzero(&d.display_id))
        {
            return id;
        }
        if let Some(id) = session
            .active_streaming_displays
            .iter()
            .find_map(|d| parse_nonzero(d))
        {
            return id;
        }
        if let Some(id) = session
            .physical_displays
            .iter()
            .filter(|d| d.main_display)
            .find_map(|d| parse_nonzero(&d.display_id))
        {
            return id;
        }
        if let Some(id) = session
            .physical_displays
            .iter()
            .find_map(|d| parse_nonzero(&d.display_id))
        {
            return id;
        }
        if let Some(id) = session
            .virtual_displays
            .iter()
            .find_map(|d| parse_nonzero(&d.display_id))
        {
            return id;
        }
        1
    }

    pub(super) fn send_pch_request_exit(&self, screen_id: Option<u64>, norm_x: f32, norm_y: f32) {
        let last_screen_id = self.authorized_session().and_then(|s| s.pch.last_screen_id);
        let resolved_id = screen_id
            .filter(|&v| v != 0)
            .or(last_screen_id)
            .filter(|&v| v != 0)
            .unwrap_or_else(|| self.resolve_pch_cursor_screen_object_id());
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(
            PchRequestEvent::exit(resolved_id, norm_x, norm_y),
        )));
    }

    pub fn handle_host_input_capture_event(&mut self, event: HostInputCaptureEvent) {
        match event {
            HostInputCaptureEvent::BackendReady { tier, backend_name } => {
                tracing::info!(?tier, %backend_name, "host evdev input capture backend ready");
                if tier == HostInputCaptureTier::LinuxEvdev {
                    self.host_capabilities.desktop_portal.evdev_input_capture = true;
                }
                self.host_input_capture_tier = Some(tier);
                self.host_input_capture_backend_name = Some(backend_name);
                self.sync_desktop_input_displays();
                self.sync_host_input_capture_config();
                self.maybe_request_pch_for_km_only_session();
                self.publish_state_snapshot();
            }
            HostInputCaptureEvent::BackendUnavailable { reason } => {
                tracing::debug!(%reason, "host evdev input capture backend unavailable");
                self.host_capabilities.desktop_portal.evdev_input_capture = false;
                self.host_input_capture_tier = None;
                self.host_input_capture_backend_name = None;
                if self.is_pch_control_engaged() {
                    self.exit_pch_to_local_desktop(
                        false,
                        HostCaptureDeactivateReason::BackendUnavailable,
                        true,
                    );
                } else {
                    self.publish_state_snapshot();
                }
            }
            HostInputCaptureEvent::EdgePushTriggered(entry) => {
                if !self.should_enable_edge_push() || self.in_pch_exit_cooldown() {
                    if let Some(capture) = &self.host_input_capture {
                        capture.exit_pch(false, HostCaptureDeactivateReason::ModeDisabled);
                        capture.configure_edge_push(self.should_enable_edge_push());
                    }
                    return;
                }
                self.desktop_input.release_all_pressed();
                let screen_id =
                    self.resolve_pch_cursor_screen_object_id_for_display(&entry.display_id);
                let Some(session) = self.authorized_session_mut() else {
                    return;
                };
                session.pch.host_input_capture_active = true;
                session.pch.requested_by_pc = true;
                session.pch.handover_requested_at = Some(Instant::now());
                session.pch.handover_queue.clear();
                session.pch.pending_deactivate_notify = None;
                session.pch.last_screen_id = Some(screen_id);
                let norm_x = if entry.norm_x.is_finite() {
                    entry.norm_x.clamp(0.0, 1.0)
                } else {
                    0.5
                };
                let norm_y = if entry.norm_y.is_finite() {
                    entry.norm_y.clamp(0.0, 1.0)
                } else {
                    0.5
                };
                tracing::info!(
                    screen_id,
                    display_id = %entry.display_id,
                    edge = ?entry.edge,
                    norm_x,
                    norm_y,
                    "sustained outer-edge push detected; sending PCHRequestEvent(enter) and buffering mouse events until PCHActiveEvent(true)"
                );
                self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(
                    PchRequestEvent::enter(screen_id, norm_x, norm_y),
                )));
                self.publish_state_snapshot();
            }
            HostInputCaptureEvent::KeyboardForwardStopped { released_keys } => {
                let Some(emit_reset) = self.authorized_session_mut().map(|session| {
                    let emit = session.pch.pending_kbd_forward_off_reset;
                    session.pch.pending_kbd_forward_off_reset = false;
                    emit
                }) else {
                    return;
                };
                for rel_key in released_keys {
                    self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(
                        rel_key,
                    )));
                }
                if emit_reset {
                    self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(
                        InputDeviceEvent::keyboard_reset(),
                    )));
                }
            }
            HostInputCaptureEvent::Deactivated {
                reason,
                released_buttons,
                released_keys,
                emit_keyboard_reset,
                emit_pch_inactive,
            } => {
                if reason == HostCaptureDeactivateReason::SessionEnded {
                    if let Some(capture) = &self.host_input_capture {
                        capture.configure_edge_push(self.should_enable_edge_push());
                    }
                    self.publish_state_snapshot();
                    return;
                }
                let (was_capture_active, was_pch_requested, pending_notify, was_session_pch) =
                    match self.authorized_session_mut() {
                        Some(session) => (
                            session.pch.host_input_capture_active,
                            session.pch.requested_by_pc,
                            session.pch.pending_deactivate_notify.take(),
                            session.pch_active,
                        ),
                        None => (false, false, None, false),
                    };
                let is_authorized = matches!(self.connection, ConnectionSlot::Authorized { .. });
                self.clear_pch_runtime_flags();
                if let Some(session) = self.authorized_session_mut() {
                    session.pch.exit_cooldown_until =
                        Some(Instant::now() + DEFAULT_PCH_EXIT_COOLDOWN);
                }
                self.desktop_input.release_all_pressed();
                self.apply_desktop_paint_cursors_to_workers();
                if let Some(capture) = &self.host_input_capture {
                    capture.configure_edge_push(self.should_enable_edge_push());
                }

                let should_notify_peer = is_authorized
                    && (was_capture_active
                        || was_session_pch
                        || was_pch_requested
                        || pending_notify.is_some());
                if is_authorized {
                    for rel_btn in released_buttons {
                        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(
                            rel_btn,
                        )));
                    }
                    for rel_key in released_keys {
                        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(
                            rel_key,
                        )));
                    }
                }
                if should_notify_peer {
                    let send_pch_exit = pending_notify.unwrap_or(emit_pch_inactive);
                    if emit_keyboard_reset {
                        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(
                            InputDeviceEvent::keyboard_reset(),
                        )));
                    }
                    if send_pch_exit {
                        self.send_pch_request_exit(None, 0.5, 0.5);
                    }
                }
                tracing::info!(
                    ?reason,
                    was_capture_active,
                    should_notify_peer,
                    "host evdev input capture deactivated"
                );
                self.publish_state_snapshot();
            }
            HostInputCaptureEvent::InputDevice(ev) => {
                let Some((pch_active, buffering_handover)) = self.authorized_session().map(|s| {
                    (
                        s.pch_active,
                        s.pch.requested_by_pc && s.pch.host_input_capture_active,
                    )
                }) else {
                    return;
                };
                if pch_active {
                    // 对齐官方 `PICO Connect.Remote Control.exe`：PCH 激活期间宿主机捕获到的所有鼠标/滚轮/键盘事件
                    // 单向转发给头显，不在 PC 侧预先双写注入滚轮也不依赖 120ms 窗口去重；
                    // 焦点命中桌面窗口时由头显统一回传 MotionEvent/InputDeviceEvent 注入本机。
                    tracing::trace!(
                        device_type = ev.device_type,
                        keycode = ev.keycode,
                        down = ev.down,
                        "forwarding host evdev InputDeviceEvent to headset"
                    );
                    self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)));
                } else if buffering_handover {
                    self.push_pch_handover_queue(ev);
                }
            }
        }
    }

    pub(super) fn sync_desktop_input_displays(&mut self) {
        if let Some(session) = self.authorized_session() {
            let mut targets: Vec<DisplayTargetGeometry> = session
                .physical_displays
                .iter()
                .map(DisplayTargetGeometry::from)
                .collect();
            for vdisp in &session.virtual_displays {
                let connector_name = session
                    .virtual_display_output_name_for(&vdisp.display_id)
                    .unwrap_or(&vdisp.display_id)
                    .to_owned();
                targets.push(DisplayTargetGeometry {
                    display_id: vdisp.display_id.clone(),
                    connector_name,
                    origin_x: vdisp.position_x,
                    origin_y: vdisp.position_y,
                    width: vdisp.width.max(1),
                    height: vdisp.height.max(1),
                });
            }
            let rects: Vec<DisplayRect> = targets
                .iter()
                .map(|t| DisplayRect {
                    display_id: t.display_id.clone(),
                    x: t.origin_x,
                    y: t.origin_y,
                    width: t.width,
                    height: t.height,
                })
                .collect();
            self.desktop_input.update_displays(targets);
            if let Some(capture) = &self.host_input_capture {
                capture.update_display_layout(rects);
            }
        } else {
            self.desktop_input.update_displays(Vec::new());
            if let Some(capture) = &self.host_input_capture {
                capture.update_display_layout(Vec::new());
            }
        }
    }

    pub fn handle_desktop_cursor_style(&mut self, update: DesktopCursorStyleUpdate) {
        let emit_style = {
            let Some(session) = self.authorized_session_mut() else {
                return;
            };
            if session.media_generation() != update.session_gen
                || (session.wireless.active_mode != ActiveStreamingMode::Desktop
                    && !session.has_active_video_stream())
            {
                return;
            }
            if !session.wireless.desktop_workers.is_empty()
                && !session
                    .wireless
                    .desktop_workers
                    .contains_key(&update.display_id)
            {
                return;
            }
            let Some(style) = session
                .cursor_style_tracker
                .observe(&update.display_id, update.style)
            else {
                return;
            };
            style
        };
        tracing::trace!(
            session_gen = update.session_gen,
            display_id = %update.display_id,
            style = ?emit_style,
            code = emit_style.as_i32(),
            "sending MouseCursorStyleEvent to headset"
        );
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::MouseCursorStyle(
            MouseCursorStyleEvent::from_style(emit_style),
        )));
    }

    pub fn remove_desktop_cursor_display(&mut self, display_id: &str) {
        let emit_style = {
            let Some(session) = self.authorized_session_mut() else {
                return;
            };
            let should_emit = session.wireless.active_mode == ActiveStreamingMode::Desktop
                || session.has_active_video_stream();
            let Some(style) = session.cursor_style_tracker.remove_display(display_id) else {
                return;
            };
            if !should_emit {
                return;
            }
            style
        };
        tracing::trace!(
            display_id,
            style = ?emit_style,
            code = emit_style.as_i32(),
            "sending MouseCursorStyleEvent to headset after display removal"
        );
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::MouseCursorStyle(
            MouseCursorStyleEvent::from_style(emit_style),
        )));
    }

    pub(super) fn build_desktop_cursor_observer(
        &mut self,
        session_gen: u64,
        display_id: &str,
    ) -> Option<CursorObserver> {
        let tx = self.cursor_style_tx.as_ref().cloned();
        let classifier = tx.as_ref().map(|_| {
            Arc::clone(
                self.cursor_classifier
                    .get_or_insert_with(|| Arc::new(CursorStyleClassifier::from_system_env())),
            )
        });
        let cursor_pos = self.host_cursor_position.clone();
        let owned_display_id = display_id.to_owned();
        Some(CursorObserver::new(move |obs| match obs {
            CursorObservation::Position {
                x,
                y,
                output_width,
                output_height,
            } => {
                cursor_pos.update(HostCursorPosition {
                    display_id: owned_display_id.clone(),
                    x,
                    y,
                    output_width,
                    output_height,
                });
            }
            CursorObservation::Hidden => {
                cursor_pos.clear_display(&owned_display_id);
                if let (Some(tx), Some(classifier)) = (&tx, &classifier) {
                    let style = classifier.classify_observation_shared(&CursorObservation::Hidden);
                    let _ = tx.try_send(DesktopCursorStyleUpdate {
                        session_gen,
                        display_id: owned_display_id.clone(),
                        style,
                    });
                }
            }
            CursorObservation::Bitmap(sample) => {
                if let (Some(tx), Some(classifier)) = (&tx, &classifier) {
                    let style = classifier.classify_bitmap_shared(&sample);
                    let _ = tx.try_send(DesktopCursorStyleUpdate {
                        session_gen,
                        display_id: owned_display_id.clone(),
                        style,
                    });
                }
            }
        }))
    }
}
