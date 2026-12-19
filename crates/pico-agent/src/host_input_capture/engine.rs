use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use pico_protocol::input::evdev::{KEY_LEFTALT, KEY_LEFTCTRL, KEY_RIGHTALT, KEY_RIGHTCTRL};
use pico_protocol::messages::InputDeviceEvent;

use crate::desktop_input::snapshot_self_uinput_inodes;

use super::edge_push::EdgePushDetector;
use super::evdev::{
    EvdevDeviceHandle, EvdevDeviceInfo, EvdevHotplugEvent, EvdevSystem, has_pressed_mouse_button,
    is_self_virtual_device,
};
use super::guards::{ForwardedButtonsGuard, ForwardedKeysGuard, ShortcutEscapeTracker};
use super::types::{
    HI_RES_WHEEL_UNITS_PER_DETENT, HostInputCaptureCommand, HostInputCaptureEvent,
    HostInputCaptureTier, HostInputEventSink, SharedCursorPosition,
};

// =============================================================================
// 5. Core Evdev Capture Engine (Shared 1:1 by Linux Runtime & Unit/Integration Tests)
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapturePhase {
    /// State A: local desktop native pass-through; ZERO `EVIOCGRAB` ever held.
    LocalDesktop,
    /// Edge-push initiated `PCHRequestEvent::enter`; mouse grabbed, waiting for `PCHActive(true)`.
    Handshaking,
    /// State B (`PCHActive == true`): mouse grabbed; keyboard grabbed ONLY if `kbd_forward_on`.
    ActivePch,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct PendingSynMotion {
    pub(super) dx: i32,
    pub(super) dy: i32,
    pub(super) wheel_v: i32,
    pub(super) wheel_v_hi_res: i32,
    pub(super) has_wheel_v_hi_res: bool,
    pub(super) wheel_h: i32,
    pub(super) wheel_h_hi_res: i32,
    pub(super) has_wheel_h_hi_res: bool,
}

impl PendingSynMotion {
    pub(super) fn is_empty(&self) -> bool {
        self.dx == 0
            && self.dy == 0
            && self.wheel_v == 0
            && self.wheel_v_hi_res == 0
            && self.wheel_h == 0
            && self.wheel_h_hi_res == 0
    }

    pub(super) fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    pub(super) fn scroll_detents(&self) -> (f32, f32) {
        let dx = if self.has_wheel_h_hi_res {
            (self.wheel_h_hi_res as f32) / HI_RES_WHEEL_UNITS_PER_DETENT
        } else {
            self.wheel_h as f32
        };
        let dy = if self.has_wheel_v_hi_res {
            (self.wheel_v_hi_res as f32) / HI_RES_WHEEL_UNITS_PER_DETENT
        } else {
            self.wheel_v as f32
        };
        (dx, dy)
    }
}

pub(super) struct TrackedEvdevDevice {
    pub(super) handle: Box<dyn EvdevDeviceHandle>,
    pub(super) is_grabbed: bool,
    pub(super) grab_skipped_busy: bool,
    pub(super) pending_mouse_grab: bool,
    pub(super) pending_keyboard_grab: bool,
    pub(super) local_pressed_buttons: BTreeSet<u32>,
    pub(super) local_pressed_keys: BTreeSet<u16>,
    pub(super) syn_motion: PendingSynMotion,
}

impl TrackedEvdevDevice {
    fn new(handle: Box<dyn EvdevDeviceHandle>) -> Self {
        Self {
            handle,
            is_grabbed: false,
            grab_skipped_busy: false,
            pending_mouse_grab: false,
            pending_keyboard_grab: false,
            local_pressed_buttons: BTreeSet::new(),
            local_pressed_keys: BTreeSet::new(),
            syn_motion: PendingSynMotion::default(),
        }
    }

    pub(super) fn info(&self) -> &EvdevDeviceInfo {
        self.handle.info()
    }
}

impl Drop for TrackedEvdevDevice {
    fn drop(&mut self) {
        if self.is_grabbed {
            let _ = self.handle.set_grab(false);
            self.is_grabbed = false;
        }
    }
}

/// Core pure-Rust state machine driving Linux `evdev` device lifecycle, on-demand `EVIOCGRAB`,
/// edge-push detection, `Ctrl+Alt+K` kernel escape, and stuck-button/key draining.
pub struct EvdevCaptureEngine {
    pub(super) system: Box<dyn EvdevSystem>,
    pub(super) devices: BTreeMap<String, TrackedEvdevDevice>,
    pub(super) phase: CapturePhase,
    pub(super) edge_push_enabled: bool,
    pub(super) kbd_forward_on: bool,
    pub(super) edge_push: EdgePushDetector,
    pub(super) cursor_position: SharedCursorPosition,
    pub(super) shortcut: ShortcutEscapeTracker,
    pub(super) forwarded_buttons: ForwardedButtonsGuard,
    pub(super) forwarded_keys: ForwardedKeysGuard,
    pub(super) reported_ready: Option<bool>,
}

impl EvdevCaptureEngine {
    pub fn new(system: Box<dyn EvdevSystem>, cursor_position: SharedCursorPosition) -> Self {
        Self {
            system,
            devices: BTreeMap::new(),
            phase: CapturePhase::LocalDesktop,
            edge_push_enabled: false,
            kbd_forward_on: false,
            edge_push: EdgePushDetector::default(),
            cursor_position,
            shortcut: ShortcutEscapeTracker::new(),
            forwarded_buttons: ForwardedButtonsGuard::default(),
            forwarded_keys: ForwardedKeysGuard::default(),
            reported_ready: None,
        }
    }

    pub fn phase(&self) -> CapturePhase {
        self.phase
    }

    pub fn is_keyboard_forwarding(&self) -> bool {
        self.phase == CapturePhase::ActivePch && self.kbd_forward_on
    }

    pub fn device_count(&self) -> usize {
        self.devices.len()
    }

    pub fn is_device_grabbed(&self, path: &str) -> bool {
        self.devices.get(path).is_some_and(|d| d.is_grabbed)
    }

    pub fn has_device(&self, path: &str) -> bool {
        self.devices.contains_key(path)
    }

    /// Initial device scan (never acquires `EVIOCGRAB` in State A).
    pub fn initial_scan(&mut self, sink: &dyn HostInputEventSink) {
        let paths = self.system.scan_device_paths();
        for path in paths {
            self.try_attach_device(&path);
        }
        self.reconcile_grabs(sink);
        self.notify_readiness_if_changed(sink);
    }

    /// Handle a single hotplug notification (`IN_CREATE | IN_ATTRIB | IN_MOVED_TO | IN_DELETE`).
    pub fn handle_hotplug(&mut self, event: EvdevHotplugEvent, sink: &dyn HostInputEventSink) {
        match event {
            EvdevHotplugEvent::AddedOrChanged(path) => {
                if !self.devices.contains_key(&path) {
                    self.try_attach_device(&path);
                    self.reconcile_grabs(sink);
                    self.notify_readiness_if_changed(sink);
                }
            }
            EvdevHotplugEvent::Removed(path) => {
                if self.remove_device(&path, sink) {
                    self.reconcile_grabs(sink);
                    self.notify_readiness_if_changed(sink);
                }
            }
        }
    }

    /// Process a control command from `DaemonCore`. Returns `true` if `Shutdown` was requested.
    pub fn handle_command(
        &mut self,
        cmd: HostInputCaptureCommand,
        now: Instant,
        sink: &dyn HostInputEventSink,
    ) -> bool {
        match cmd {
            HostInputCaptureCommand::ConfigureEdgePush { enabled } => {
                self.edge_push_enabled = enabled;
                if !enabled {
                    self.edge_push.reset_accumulator();
                }
                false
            }
            HostInputCaptureCommand::UpdateDisplayLayout(displays) => {
                self.edge_push.set_displays(displays);
                false
            }
            HostInputCaptureCommand::EnterPch { keyboard_forward } => {
                self.phase = CapturePhase::ActivePch;
                self.kbd_forward_on = keyboard_forward;
                self.edge_push.reset_accumulator();
                self.shortcut.clear_exit_latch();
                // Allow retrying any previously busy devices on fresh PCH activation.
                for dev in self.devices.values_mut() {
                    dev.grab_skipped_busy = false;
                }
                self.reconcile_grabs(sink);
                false
            }
            HostInputCaptureCommand::SetKeyboardForward(forward) => {
                let was_on = self.kbd_forward_on;
                self.kbd_forward_on = forward;
                if !forward && was_on {
                    // Release keyboard grabs immediately while preserving mouse grabs in State B.
                    self.reconcile_grabs(sink);
                    let released_keys = self.forwarded_keys.drain_release_events();
                    sink.emit(HostInputCaptureEvent::KeyboardForwardStopped { released_keys });
                } else {
                    for dev in self.devices.values_mut() {
                        if dev.info().is_keyboard {
                            dev.grab_skipped_busy = false;
                        }
                    }
                    self.reconcile_grabs(sink);
                }
                false
            }
            HostInputCaptureCommand::ExitPch {
                remote_initiated,
                reason,
            } => {
                self.exit_to_local_desktop(remote_initiated, reason, now, sink);
                false
            }
            HostInputCaptureCommand::Shutdown => {
                self.release_all_grabs();
                self.devices.clear();
                true
            }
        }
    }

    /// Drain all currently open devices (used both by the Linux `poll` loop and direct unit tests).
    pub fn poll_all_devices(&mut self, now: Instant, sink: &dyn HostInputEventSink) {
        let paths: Vec<String> = self.devices.keys().cloned().collect();
        for path in paths {
            self.poll_device(&path, now, sink);
        }
    }

    /// Drain pending evdev events from a single device path.
    pub fn poll_device(&mut self, path: &str, now: Instant, sink: &dyn HostInputEventSink) {
        let mut raw_events = Vec::new();
        let read_res = match self.devices.get_mut(path) {
            Some(dev) => dev.handle.read_events(&mut raw_events),
            None => return,
        };
        if let Err(errno) = read_res {
            if errno == libc::ENODEV {
                tracing::debug!(target: super::LOG_TARGET, path, "evdev device disconnected (ENODEV); unloading");
                if self.remove_device(path, sink) {
                    self.reconcile_grabs(sink);
                    self.notify_readiness_if_changed(sink);
                }
            } else {
                tracing::debug!(target: super::LOG_TARGET, path, errno, "evdev read error");
            }
            return;
        }
        if raw_events.is_empty() {
            return;
        }
        for ev in raw_events {
            self.process_raw_event(path, ev, now, sink);
        }
    }

    fn try_attach_device(&mut self, path: &str) {
        let mut excluded = snapshot_self_uinput_inodes();
        excluded.extend(self.system.extra_excluded_inodes());
        let dev = match self.system.open_device(path) {
            Ok(d) => d,
            Err(errno) => {
                tracing::trace!(target: super::LOG_TARGET, path, errno, "skipping unreadable evdev node");
                return;
            }
        };
        let info = dev.info();
        if is_self_virtual_device(info, &excluded) {
            tracing::debug!(
                target: super::LOG_TARGET,
                path,
                name = %info.name,
                vendor = format_args!("{:#06x}", info.id.vendor),
                product = format_args!("{:#06x}", info.id.product),
                st_dev = info.st_dev,
                st_ino = info.st_ino,
                "excluding self virtual input device from evdev capture"
            );
            return;
        }
        if !info.is_mouse && !info.is_keyboard {
            return;
        }
        tracing::debug!(
            target: super::LOG_TARGET,
            path,
            name = %info.name,
            is_mouse = info.is_mouse,
            is_keyboard = info.is_keyboard,
            hi_res_v = info.has_rel_wheel_hi_res,
            hi_res_h = info.has_rel_hwheel_hi_res,
            "attached evdev input device"
        );
        self.devices
            .insert(path.to_owned(), TrackedEvdevDevice::new(dev));
    }

    pub(super) fn remove_device(&mut self, path: &str, sink: &dyn HostInputEventSink) -> bool {
        let Some(mut removed) = self.devices.remove(path) else {
            return false;
        };
        if removed.is_grabbed {
            let _ = removed.handle.set_grab(false);
            removed.is_grabbed = false;
        }

        let currently_engaged = self.phase != CapturePhase::LocalDesktop;
        for &code in &removed.local_pressed_keys {
            if matches!(
                code,
                KEY_LEFTCTRL | KEY_RIGHTCTRL | KEY_LEFTALT | KEY_RIGHTALT
            ) && !self
                .devices
                .values()
                .any(|d| d.local_pressed_keys.contains(&code))
            {
                let _ = self.shortcut.on_key(code, false, currently_engaged);
            }
        }

        if currently_engaged {
            for &btn in &removed.local_pressed_buttons {
                let still_held_elsewhere = self
                    .devices
                    .values()
                    .any(|d| d.local_pressed_buttons.contains(&btn));
                if !still_held_elsewhere && self.forwarded_buttons.is_pressed(btn) {
                    self.forwarded_buttons.record(btn, false);
                    if let Some(ev) = InputDeviceEvent::mouse_button_evdev(btn, false) {
                        sink.emit(HostInputCaptureEvent::InputDevice(ev));
                    }
                }
            }
            for &key in &removed.local_pressed_keys {
                let still_held_elsewhere = self
                    .devices
                    .values()
                    .any(|d| d.local_pressed_keys.contains(&key));
                if !still_held_elsewhere && self.forwarded_keys.is_pressed(key) {
                    self.forwarded_keys.record(key, false);
                    sink.emit(HostInputCaptureEvent::InputDevice(
                        InputDeviceEvent::keyboard_uinput(key, false),
                    ));
                }
            }
        }
        true
    }

    fn has_usable_devices(&self) -> bool {
        self.devices.values().any(|d| d.info().is_mouse)
    }

    pub(super) fn notify_readiness_if_changed(&mut self, sink: &dyn HostInputEventSink) {
        let usable = self.has_usable_devices();
        if self.reported_ready == Some(usable) {
            return;
        }
        self.reported_ready = Some(usable);
        if usable {
            sink.emit(HostInputCaptureEvent::BackendReady {
                tier: HostInputCaptureTier::LinuxEvdev,
                backend_name: HostInputCaptureTier::LinuxEvdev.backend_name().to_owned(),
            });
        } else {
            sink.emit(HostInputCaptureEvent::BackendUnavailable {
                reason: "no readable /dev/input/event* relative pointer (mouse) device (ensure a mouse is connected and user belongs to the input group)".to_owned(),
            });
        }
    }

    pub(super) fn any_mouse_button_currently_pressed(&self) -> bool {
        for dev in self.devices.values() {
            if !dev.info().is_mouse {
                continue;
            }
            if !dev.local_pressed_buttons.is_empty() {
                return true;
            }
            if let Ok(keys) = dev.handle.query_pressed_keys()
                && has_pressed_mouse_button(&keys)
            {
                return true;
            }
        }
        false
    }

    pub(super) fn query_kernel_ctrl_alt_held(&self) -> (bool, bool) {
        let mut ctrl = false;
        let mut alt = false;
        for dev in self.devices.values() {
            if !dev.info().is_keyboard {
                continue;
            }
            if let Ok(keys) = dev.handle.query_pressed_keys() {
                for code in keys {
                    if code == KEY_LEFTCTRL || code == KEY_RIGHTCTRL {
                        ctrl = true;
                    } else if code == KEY_LEFTALT || code == KEY_RIGHTALT {
                        alt = true;
                    }
                }
            }
        }
        (ctrl, alt)
    }
}
