use std::time::Instant;

use pico_protocol::input::PICO_WHEEL_UNITS_PER_DETENT;
use pico_protocol::input::evdev::KEY_K;
use pico_protocol::messages::InputDeviceEvent;

use super::engine::{CapturePhase, EvdevCaptureEngine};
use super::evdev::{
    EvdevGrabResult, RawEvdevEvent, has_pressed_keyboard_key, has_pressed_mouse_button,
    is_evdev_mouse_button, is_standard_keyboard_key,
};
use super::guards::ShortcutKeyDecision;
use super::types::{
    EV_KEY, EV_REL, EV_SYN, HostCaptureDeactivateReason, HostInputCaptureEvent, HostInputEventSink,
    REL_HWHEEL, REL_HWHEEL_HI_RES, REL_WHEEL, REL_WHEEL_HI_RES, REL_X, REL_Y, SYN_REPORT,
};

impl EvdevCaptureEngine {
    pub(super) fn reconcile_grabs(&mut self, sink: &dyn HostInputEventSink) {
        let want_mouse_grab = matches!(
            self.phase,
            CapturePhase::Handshaking | CapturePhase::ActivePch
        );
        let want_kbd_grab = self.phase == CapturePhase::ActivePch && self.kbd_forward_on;

        let mut disconnected_paths = Vec::new();
        for (path, dev) in &mut self.devices {
            let is_mouse = dev.info().is_mouse;
            let is_kbd = dev.info().is_keyboard;
            let needs_mouse = is_mouse && want_mouse_grab;
            let needs_kbd = is_kbd && want_kbd_grab;
            let needs_grab = needs_mouse || needs_kbd;

            if !needs_grab {
                dev.pending_mouse_grab = false;
                dev.pending_keyboard_grab = false;
                dev.grab_skipped_busy = false;
                if dev.is_grabbed {
                    let _ = dev.handle.set_grab(false);
                    dev.is_grabbed = false;
                }
                continue;
            }

            if dev.is_grabbed || dev.grab_skipped_busy {
                continue;
            }

            // Before calling EVIOCGRAB(1), verify via EVIOCGKEY + local tracking that no
            // mouse button (for mouse grab) or standard key (for keyboard grab) is currently
            // held, preventing stuck presses on the host compositor.
            let kernel_pressed = match dev.handle.query_pressed_keys() {
                Ok(keys) => keys,
                Err(libc::ENODEV) => {
                    disconnected_paths.push(path.clone());
                    continue;
                }
                Err(_) => Vec::new(),
            };

            let mouse_blocked = needs_mouse
                && (!dev.local_pressed_buttons.is_empty()
                    || has_pressed_mouse_button(&kernel_pressed));
            let kbd_blocked = needs_kbd
                && (!dev.local_pressed_keys.is_empty()
                    || has_pressed_keyboard_key(&kernel_pressed));

            if mouse_blocked || kbd_blocked {
                dev.pending_mouse_grab = mouse_blocked;
                dev.pending_keyboard_grab = kbd_blocked;
                tracing::trace!(
                    target: super::LOG_TARGET,
                    path,
                    mouse_blocked,
                    kbd_blocked,
                    "deferring EVIOCGRAB(1) until pressed host buttons/keys release"
                );
                continue;
            }

            dev.pending_mouse_grab = false;
            dev.pending_keyboard_grab = false;
            match dev.handle.set_grab(true) {
                EvdevGrabResult::Acquired => {
                    dev.is_grabbed = true;
                    tracing::debug!(target: super::LOG_TARGET, path, name = %dev.info().name, "acquired evdev EVIOCGRAB(1)");
                }
                EvdevGrabResult::Busy => {
                    // Underlying physical device already exclusively grabbed (e.g. by keyd):
                    // silently skip without error so keyd's virtual output device is used cleanly.
                    dev.grab_skipped_busy = true;
                    tracing::debug!(
                        target: super::LOG_TARGET,
                        path,
                        name = %dev.info().name,
                        "skipped evdev EVIOCGRAB(1) due to EBUSY (device held by another daemon such as keyd)"
                    );
                }
                EvdevGrabResult::Disconnected => {
                    disconnected_paths.push(path.clone());
                }
                EvdevGrabResult::Error(errno) => {
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        path,
                        name = %dev.info().name,
                        errno,
                        "evdev EVIOCGRAB(1) failed"
                    );
                }
            }
        }

        if !disconnected_paths.is_empty() {
            for p in disconnected_paths {
                self.remove_device(&p, sink);
            }
            self.notify_readiness_if_changed(sink);
        }
    }

    pub(super) fn release_all_grabs(&mut self) {
        for dev in self.devices.values_mut() {
            dev.pending_mouse_grab = false;
            dev.pending_keyboard_grab = false;
            dev.grab_skipped_busy = false;
            if dev.is_grabbed {
                let _ = dev.handle.set_grab(false);
                dev.is_grabbed = false;
            }
        }
    }

    pub(super) fn exit_to_local_desktop(
        &mut self,
        remote_initiated: bool,
        reason: HostCaptureDeactivateReason,
        now: Instant,
        sink: &dyn HostInputEventSink,
    ) {
        let was_engaged = self.phase != CapturePhase::LocalDesktop;
        self.phase = CapturePhase::LocalDesktop;
        self.kbd_forward_on = false;
        self.release_all_grabs();
        self.edge_push.arm_cooldown_at(now);
        self.shortcut.reset_modifiers();
        if reason != HostCaptureDeactivateReason::ShortcutToggle {
            self.shortcut.clear_exit_latch();
        }
        let released_buttons = self.forwarded_buttons.drain_release_events();
        let released_keys = self.forwarded_keys.drain_release_events();
        if was_engaged || !released_buttons.is_empty() || !released_keys.is_empty() {
            sink.emit(HostInputCaptureEvent::Deactivated {
                reason,
                released_buttons,
                released_keys,
                emit_keyboard_reset: was_engaged,
                emit_pch_inactive: was_engaged && !remote_initiated,
            });
        }
    }

    pub(super) fn process_raw_event(
        &mut self,
        path: &str,
        ev: RawEvdevEvent,
        now: Instant,
        sink: &dyn HostInputEventSink,
    ) {
        match ev.type_ {
            EV_REL => {
                let Some(dev) = self.devices.get_mut(path) else {
                    return;
                };
                if !dev.info().is_mouse {
                    return;
                }
                match ev.code {
                    REL_X => dev.syn_motion.dx = dev.syn_motion.dx.saturating_add(ev.value),
                    REL_Y => dev.syn_motion.dy = dev.syn_motion.dy.saturating_add(ev.value),
                    REL_WHEEL => {
                        dev.syn_motion.wheel_v = dev.syn_motion.wheel_v.saturating_add(ev.value)
                    }
                    REL_WHEEL_HI_RES => {
                        dev.syn_motion.has_wheel_v_hi_res = true;
                        dev.syn_motion.wheel_v_hi_res =
                            dev.syn_motion.wheel_v_hi_res.saturating_add(ev.value);
                    }
                    REL_HWHEEL => {
                        dev.syn_motion.wheel_h = dev.syn_motion.wheel_h.saturating_add(ev.value)
                    }
                    REL_HWHEEL_HI_RES => {
                        dev.syn_motion.has_wheel_h_hi_res = true;
                        dev.syn_motion.wheel_h_hi_res =
                            dev.syn_motion.wheel_h_hi_res.saturating_add(ev.value);
                    }
                    _ => {}
                }
            }
            EV_SYN if ev.code == SYN_REPORT => {
                self.flush_device_syn_motion(path, now, sink);
            }
            EV_KEY => {
                // Flush any accumulated relative motion before a button click to preserve exact order.
                self.flush_device_syn_motion(path, now, sink);
                self.process_key_event(path, ev.code, ev.value, now, sink);
            }
            _ => {}
        }
    }

    fn flush_device_syn_motion(&mut self, path: &str, now: Instant, sink: &dyn HostInputEventSink) {
        let (motion, is_grabbed) = match self.devices.get_mut(path) {
            Some(dev) => {
                if dev.syn_motion.is_empty() {
                    return;
                }
                (dev.syn_motion.take(), dev.is_grabbed)
            }
            None => return,
        };

        match self.phase {
            CapturePhase::LocalDesktop => {
                // State A: passive read-only outer-edge sustained push detection (NEVER grabs).
                if !self.edge_push_enabled || (motion.dx == 0 && motion.dy == 0) {
                    return;
                }
                let cursor = self.cursor_position.snapshot();
                let any_btn_local = self
                    .devices
                    .values()
                    .any(|d| d.info().is_mouse && !d.local_pressed_buttons.is_empty());
                if let Some(entry) = self.edge_push.on_relative_motion(
                    motion.dx,
                    motion.dy,
                    cursor.as_ref(),
                    any_btn_local,
                    now,
                ) {
                    // Double-check kernel EVIOCGKEY before crossing so dragging/scrolling NEVER
                    // triggers false entry even if a button press predated device attach.
                    if self.any_mouse_button_currently_pressed() {
                        self.edge_push.reset_accumulator();
                        return;
                    }
                    self.phase = CapturePhase::Handshaking;
                    self.kbd_forward_on = false;
                    self.shortcut.clear_exit_latch();
                    for dev in self.devices.values_mut() {
                        if dev.info().is_mouse {
                            dev.grab_skipped_busy = false;
                        }
                    }
                    self.reconcile_grabs(sink);
                    sink.emit(HostInputCaptureEvent::EdgePushTriggered(entry));
                }
            }
            CapturePhase::Handshaking | CapturePhase::ActivePch => {
                // Only emit captured motion/scroll from devices we actually grabbed (or when mouse
                // grab is active and not skipped-busy). Never double-emit from a device whose grab
                // was deferred because a host button was still being released.
                if !is_grabbed {
                    return;
                }
                if motion.dx != 0 || motion.dy != 0 {
                    sink.emit(HostInputCaptureEvent::InputDevice(
                        InputDeviceEvent::mouse_move_relative(motion.dx as f32, motion.dy as f32),
                    ));
                }
                let (detents_x, detents_y) = motion.scroll_detents();
                if detents_x.abs() > f32::EPSILON || detents_y.abs() > f32::EPSILON {
                    let pico_dx = detents_x * PICO_WHEEL_UNITS_PER_DETENT;
                    let pico_dy = detents_y * PICO_WHEEL_UNITS_PER_DETENT;
                    sink.emit(HostInputCaptureEvent::InputDevice(
                        InputDeviceEvent::mouse_scroll(pico_dx, pico_dy),
                    ));
                }
            }
        }
    }

    fn process_key_event(
        &mut self,
        path: &str,
        code: u16,
        value: i32,
        now: Instant,
        sink: &dyn HostInputEventSink,
    ) {
        // value: 0 = release, 1 = press, 2 = autorepeat.
        if value == 2 {
            // Ignore kernel autorepeat so held Ctrl+Alt+K never retriggers and remote press state
            // stays strictly balanced.
            return;
        }
        let pressed = value != 0;

        if is_evdev_mouse_button(code) {
            let btn = u32::from(code);
            let (was_grabbed, was_pending_grab) = match self.devices.get_mut(path) {
                Some(dev) => {
                    if !dev.info().is_mouse {
                        return;
                    }
                    if pressed {
                        dev.local_pressed_buttons.insert(btn);
                    } else {
                        dev.local_pressed_buttons.remove(&btn);
                    }
                    (dev.is_grabbed, dev.pending_mouse_grab)
                }
                None => return,
            };

            if pressed {
                self.edge_push.reset_accumulator();
            }

            if !pressed && was_pending_grab {
                // Host button just released -> try completing deferred EVIOCGRAB(1) immediately.
                self.reconcile_grabs(sink);
                return;
            }

            if matches!(
                self.phase,
                CapturePhase::Handshaking | CapturePhase::ActivePch
            ) && was_grabbed
                && let Some(msg) = InputDeviceEvent::mouse_button_evdev(btn, pressed)
            {
                self.forwarded_buttons.record(btn, pressed);
                sink.emit(HostInputCaptureEvent::InputDevice(msg));
            }
            return;
        }

        // Keyboard key event (0..=248 or extended keys).
        let (is_kbd, was_grabbed, was_pending_kbd_grab) = match self.devices.get_mut(path) {
            Some(dev) => {
                if !dev.info().is_keyboard {
                    return;
                }
                if is_standard_keyboard_key(code) {
                    if pressed {
                        dev.local_pressed_keys.insert(code);
                    } else {
                        dev.local_pressed_keys.remove(&code);
                    }
                }
                (true, dev.is_grabbed, dev.pending_keyboard_grab)
            }
            None => return,
        };
        if !is_kbd {
            return;
        }

        let currently_engaged = self.phase != CapturePhase::LocalDesktop;
        let (kernel_ctrl, kernel_alt) = if code == KEY_K && pressed {
            self.query_kernel_ctrl_alt_held()
        } else {
            (false, false)
        };
        let decision = self.shortcut.on_key_with_kernel_modifiers(
            code,
            pressed,
            kernel_ctrl,
            kernel_alt,
            currently_engaged,
        );

        match decision {
            ShortcutKeyDecision::TriggerExit => {
                tracing::info!(
                    target: super::LOG_TARGET,
                    "Ctrl+Alt+K pressed at evdev layer; exiting PCH capture and releasing all grabs"
                );
                self.exit_to_local_desktop(
                    false,
                    HostCaptureDeactivateReason::ShortcutToggle,
                    now,
                    sink,
                );
                return;
            }
            ShortcutKeyDecision::Swallow => {
                return;
            }
            ShortcutKeyDecision::Forward => {}
        }

        if !pressed && was_pending_kbd_grab {
            // Host key just released while waiting to acquire keyboard grab for kbd_forward_on.
            self.reconcile_grabs(sink);
            return;
        }

        // Only forward keyboard events to the headset in State B when kbd_forward_on == true AND
        // this keyboard device is actually grabbed.
        if self.phase == CapturePhase::ActivePch && self.kbd_forward_on && was_grabbed {
            self.forwarded_keys.record(code, pressed);
            sink.emit(HostInputCaptureEvent::InputDevice(
                InputDeviceEvent::keyboard_uinput(code, pressed),
            ));
        }
    }
}
