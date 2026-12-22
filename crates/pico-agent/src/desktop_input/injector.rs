use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pico_protocol::input::evdev::BTN_LEFT;
use pico_protocol::input::{
    MOTION_AXIS_HSCROLL, PICO_WHEEL_UNITS_PER_DETENT, SCROLL_VALUE120_PER_DETENT,
    input_device_key_to_evdev, pico_mouse_button_to_evdev,
};
use pico_protocol::messages::{
    HMD_MOUSE_SCROLL_KEYCODE, InputDeviceEvent, InputDeviceType, MOTION_ACTION_BUTTON_PRESS,
    MOTION_ACTION_BUTTON_RELEASE, MOTION_ACTION_CANCEL, MOTION_ACTION_DOWN,
    MOTION_ACTION_HOVER_ENTER, MOTION_ACTION_HOVER_EXIT, MOTION_ACTION_HOVER_MOVE,
    MOTION_ACTION_MOVE, MOTION_ACTION_SCROLL, MOTION_ACTION_UP, MOUSE_MOVE_KEYCODE,
    MOUSE_WHEEL_KEYCODE, MotionEvent, XR_SHELL_SOURCE_DISPLAY_REGION, XrShellInputButtonEvent,
};

use super::types::{
    DesktopInputBackend, DesktopInputCommand, DisplayTargetGeometry, clamp_norm_coord,
    normalize_motion_scroll_detents,
};
use super::worker::{
    DEFAULT_STALE_INPUT_AGE, InputWorkerQueue, WorkerBackendSlot, run_input_worker,
};

/// Non-blocking handle owned by `DaemonCore` that translates headset wire events into
/// `DesktopInputCommand`s and dispatches them to the dedicated input worker thread.
pub struct DesktopInputInjector {
    queue: Option<Arc<InputWorkerQueue>>,
    portal_cancel_tx: Option<tokio::sync::watch::Sender<bool>>,
    worker: Option<JoinHandle<()>>,
    last_display_id: String,
}

impl DesktopInputInjector {
    /// Production constructor: spawns the worker thread lazily without opening any host input
    /// device until the first authorized desktop input event arrives.
    pub fn new_lazy() -> Self {
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        Self::spawn_with_init(Some(cancel_tx), DEFAULT_STALE_INPUT_AGE, move || {
            WorkerBackendSlot::LazyAuto {
                backend: None,
                last_failed_at: None,
                portal_restore_token: None,
                cancel_rx,
            }
        })
    }

    /// Construct with an explicit `Send` backend (for isolated unit/integration testing).
    pub fn with_backend(backend: Box<dyn DesktopInputBackend + Send>) -> Self {
        Self::with_backend_and_stale_timeout(backend, DEFAULT_STALE_INPUT_AGE)
    }

    /// Construct with an explicit `Send` backend and custom stale-press expiry threshold
    /// (used by deterministic tests simulating slow interactive Portal prompts).
    pub fn with_backend_and_stale_timeout(
        backend: Box<dyn DesktopInputBackend + Send>,
        stale_max_age: Duration,
    ) -> Self {
        Self::spawn_with_init(None, stale_max_age, move || {
            WorkerBackendSlot::Fixed(backend)
        })
    }

    /// Construct a no-op injector that discards all commands without spawning a thread.
    pub fn disabled() -> Self {
        Self {
            queue: None,
            portal_cancel_tx: None,
            worker: None,
            last_display_id: String::new(),
        }
    }

    fn spawn_with_init<F>(
        portal_cancel_tx: Option<tokio::sync::watch::Sender<bool>>,
        stale_max_age: Duration,
        init_slot: F,
    ) -> Self
    where
        F: FnOnce() -> WorkerBackendSlot + Send + 'static,
    {
        let queue = Arc::new(InputWorkerQueue::new());
        let worker_queue = Arc::clone(&queue);
        let worker = thread::Builder::new()
            .name("pico-desktop-input".to_owned())
            .spawn(move || {
                let slot = init_slot();
                run_input_worker(slot, worker_queue, stale_max_age);
            })
            .ok();
        let active_queue = worker.as_ref().map(|_| queue);
        Self {
            queue: active_queue,
            portal_cancel_tx,
            worker,
            last_display_id: String::new(),
        }
    }

    fn send_cmd(&self, cmd: DesktopInputCommand, droppable: bool) {
        let Some(queue) = &self.queue else {
            return;
        };
        queue.push(cmd, droppable);
    }

    pub fn update_displays(&mut self, displays: Vec<DisplayTargetGeometry>) {
        if self.last_display_id.is_empty()
            && let Some(first) = displays.first()
        {
            self.last_display_id = first.display_id.clone();
        }
        self.send_cmd(DesktopInputCommand::UpdateDisplays(displays), false);
    }

    /// Position the host pointer at a normalized coordinate on the target display (non-droppable).
    /// Also wakes compositors (such as `niri` with `cursor { hide-when-typing }`) out of
    /// `PointerVisibility::Disabled` back into `Visible` with refreshed hover focus.
    pub fn warp_pointer_absolute(&mut self, display_id: &str, norm_x: f32, norm_y: f32) {
        let trimmed = display_id.trim();
        let target_id = if !trimmed.is_empty() {
            self.last_display_id = trimmed.to_owned();
            trimmed.to_owned()
        } else {
            self.last_display_id.clone()
        };
        self.send_cmd(
            DesktopInputCommand::MotionAbsolute {
                display_id: target_id,
                norm_x: clamp_norm_coord(norm_x),
                norm_y: clamp_norm_coord(norm_y),
            },
            false,
        );
    }

    /// Emit a zero-displacement relative pointer motion frame (non-droppable) to wake compositor
    /// pointer visibility when `hide-when-typing` has hidden/disabled the pointer without shifting
    /// its logical position.
    pub fn nudge_pointer_visibility(&self) {
        self.send_cmd(
            DesktopInputCommand::MotionRelative { dx: 0.0, dy: 0.0 },
            false,
        );
    }

    /// Translate and enqueue a headset `MotionEvent` (ray hover, touch down/up, drag, scroll).
    pub fn handle_motion_event(&mut self, ev: &MotionEvent) {
        let display_id = if !ev.display_id.trim().is_empty() {
            let trimmed = ev.display_id.trim().to_owned();
            self.last_display_id = trimmed.clone();
            trimmed
        } else {
            self.last_display_id.clone()
        };

        let nx = clamp_norm_coord(ev.norm_x);
        let ny = clamp_norm_coord(ev.norm_y);

        match ev.action {
            MOTION_ACTION_HOVER_MOVE | MOTION_ACTION_MOVE | MOTION_ACTION_HOVER_ENTER => {
                self.send_cmd(
                    DesktopInputCommand::MotionAbsolute {
                        display_id,
                        norm_x: nx,
                        norm_y: ny,
                    },
                    true,
                );
            }
            MOTION_ACTION_DOWN | MOTION_ACTION_BUTTON_PRESS => {
                self.send_cmd(
                    DesktopInputCommand::MotionAbsolute {
                        display_id,
                        norm_x: nx,
                        norm_y: ny,
                    },
                    false,
                );
                self.send_cmd(
                    DesktopInputCommand::PointerButton {
                        evdev_button: BTN_LEFT,
                        pressed: true,
                    },
                    false,
                );
            }
            MOTION_ACTION_UP | MOTION_ACTION_CANCEL | MOTION_ACTION_BUTTON_RELEASE => {
                self.send_cmd(
                    DesktopInputCommand::MotionAbsolute {
                        display_id,
                        norm_x: nx,
                        norm_y: ny,
                    },
                    false,
                );
                self.send_cmd(
                    DesktopInputCommand::PointerButton {
                        evdev_button: BTN_LEFT,
                        pressed: false,
                    },
                    false,
                );
            }
            MOTION_ACTION_SCROLL => {
                self.send_cmd(
                    DesktopInputCommand::MotionAbsolute {
                        display_id,
                        norm_x: nx,
                        norm_y: ny,
                    },
                    true,
                );
                if ev.axis_value != 0 {
                    let delta = normalize_motion_scroll_detents(ev.axis_value);
                    let (dx, dy) = if ev.axis_type == MOTION_AXIS_HSCROLL {
                        (delta, 0.0)
                    } else {
                        (0.0, delta)
                    };
                    self.send_cmd(DesktopInputCommand::PointerScroll { dx, dy }, false);
                }
            }
            MOTION_ACTION_HOVER_EXIT => {
                tracing::trace!(
                    target: super::LOG_TARGET,
                    display_id = %display_id,
                    "ray pointer exited display bounds; releasing all pressed desktop virtual inputs"
                );
                self.release_all_pressed();
            }
            other => {
                tracing::trace!(
                    target: super::LOG_TARGET,
                    display_id = %display_id,
                    action = other,
                    x = nx,
                    y = ny,
                    "ignoring unrecognized MotionEvent action"
                );
            }
        }
    }

    /// Handle a headset `XRShellInputButtonEvent` without injecting desktop virtual pointer clicks.
    ///
    /// Per `S09_desktop.pcapng`, `source_type = 99` indicates whether the headset ray is inside
    /// the desktop display region (`active = true` enter, `false` leave), and `source_type = 2`
    /// carries controller shell button metadata (`button_id`). Actual desktop clicks arrive via
    /// `MotionEvent` and `InputDeviceEvent`. Leaving the display region releases all pressed
    /// virtual pointer/keyboard state to prevent compositor click-grab deadlocks.
    pub fn handle_shell_button_event(&mut self, ev: &XrShellInputButtonEvent) {
        if ev.source_type == XR_SHELL_SOURCE_DISPLAY_REGION && !ev.active {
            tracing::trace!(
                target: super::LOG_TARGET,
                sample_time_ms = ev.sample_time_ms,
                source_type = ev.source_type,
                button_id = ev.button_id,
                "headset ray left desktop display region; releasing all pressed desktop virtual inputs"
            );
            self.release_all_pressed();
        } else {
            tracing::trace!(
                target: super::LOG_TARGET,
                sample_time_ms = ev.sample_time_ms,
                source_type = ev.source_type,
                button_id = ev.button_id,
                active = ev.active,
                "ignoring non-click XRShellInputButtonEvent"
            );
        }
    }

    /// Translate and enqueue an `HMD -> PC` `InputDeviceEvent` (keyboard, mouse, wheel, reset).
    pub fn handle_input_device_event(&mut self, ev: &InputDeviceEvent) {
        let Some(dev_type) = ev.device_type_enum() else {
            tracing::trace!(
                target: super::LOG_TARGET,
                device_type = ev.device_type,
                keycode = ev.keycode,
                "ignoring InputDeviceEvent with unknown device_type"
            );
            return;
        };

        match dev_type {
            InputDeviceType::KeyboardReset => {
                self.release_all_pressed();
            }
            InputDeviceType::Mouse => match ev.keycode {
                HMD_MOUSE_SCROLL_KEYCODE if !ev.down => {
                    let is_touchpad = ev
                        .relative
                        .is_some_and(|pt| pt.z.is_finite() && (pt.z as i32) == 1);
                    let (dx, dy) = ev.absolute.as_ref().map_or((0.0, 0.0), |pt| {
                        if is_touchpad {
                            let dx = if pt.x.is_finite() {
                                -pt.x / SCROLL_VALUE120_PER_DETENT
                            } else {
                                0.0
                            };
                            let dy = if pt.y.is_finite() {
                                pt.y / SCROLL_VALUE120_PER_DETENT
                            } else {
                                0.0
                            };
                            (dx, dy)
                        } else {
                            let dx = -convert_hmd_mouse_wheel_axis_to_detents(pt.x);
                            let dy = convert_hmd_mouse_wheel_axis_to_detents(pt.y);
                            (dx, dy)
                        }
                    });
                    if dx.abs() > f32::EPSILON || dy.abs() > f32::EPSILON {
                        self.send_cmd(DesktopInputCommand::PointerScroll { dx, dy }, false);
                    }
                }
                MOUSE_MOVE_KEYCODE => {
                    let abs_pt = ev.absolute.as_ref().filter(|pt| {
                        pt.x.is_finite() && pt.y.is_finite() && (pt.x != 0.0 || pt.y != 0.0)
                    });
                    let rel_pt = ev.relative.as_ref().filter(|pt| {
                        pt.x.is_finite() && pt.y.is_finite() && (pt.x != 0.0 || pt.y != 0.0)
                    });
                    if let Some(pt) = abs_pt
                        && !self.last_display_id.is_empty()
                    {
                        self.send_cmd(
                            DesktopInputCommand::MotionAbsolute {
                                display_id: self.last_display_id.clone(),
                                norm_x: clamp_norm_coord(pt.x),
                                norm_y: clamp_norm_coord(pt.y),
                            },
                            true,
                        );
                    } else if let Some(pt) = rel_pt {
                        self.send_cmd(
                            DesktopInputCommand::MotionRelative { dx: pt.x, dy: pt.y },
                            true,
                        );
                    }
                }
                MOUSE_WHEEL_KEYCODE => {
                    let (dx, dy) = ev.relative.as_ref().map_or((0.0, 0.0), |pt| {
                        (
                            if pt.x.is_finite() {
                                pt.x / PICO_WHEEL_UNITS_PER_DETENT
                            } else {
                                0.0
                            },
                            if pt.y.is_finite() {
                                pt.y / PICO_WHEEL_UNITS_PER_DETENT
                            } else {
                                0.0
                            },
                        )
                    });
                    if dx.abs() > f32::EPSILON || dy.abs() > f32::EPSILON {
                        self.send_cmd(DesktopInputCommand::PointerScroll { dx, dy }, false);
                    }
                }
                other => {
                    if let Some(evdev_button) = pico_mouse_button_to_evdev(other) {
                        self.send_cmd(
                            DesktopInputCommand::PointerButton {
                                evdev_button,
                                pressed: ev.down,
                            },
                            false,
                        );
                    } else {
                        tracing::trace!(
                            target: super::LOG_TARGET,
                            keycode = other,
                            down = ev.down,
                            "unmapped mouse InputDeviceEvent keycode"
                        );
                    }
                }
            },
            InputDeviceType::KeyboardApple
            | InputDeviceType::KeyboardWindows
            | InputDeviceType::KeyboardUInput
            | InputDeviceType::KeyboardAndroid => {
                if let Some(evdev_key) = input_device_key_to_evdev(dev_type, ev.keycode) {
                    self.send_cmd(
                        DesktopInputCommand::Key {
                            evdev_key,
                            pressed: ev.down,
                        },
                        false,
                    );
                } else {
                    tracing::trace!(
                        target: super::LOG_TARGET,
                        ?dev_type,
                        keycode = ev.keycode,
                        down = ev.down,
                        "unmapped keyboard InputDeviceEvent keycode"
                    );
                }
            }
        }
    }

    /// Inject logical mouse wheel detents (`+dx` = right, `+dy` = scroll UP) into the local desktop.
    pub fn inject_pointer_scroll(&mut self, dx: f32, dy: f32) {
        let valid_x = if dx.is_finite() { dx } else { 0.0 };
        let valid_y = if dy.is_finite() { dy } else { 0.0 };
        if valid_x.abs() > f32::EPSILON || valid_y.abs() > f32::EPSILON {
            self.send_cmd(
                DesktopInputCommand::PointerScroll {
                    dx: valid_x,
                    dy: valid_y,
                },
                false,
            );
        }
    }

    /// Release all currently pressed mouse buttons and keyboard keys (anti-stuck-key safeguard).
    pub fn release_all_pressed(&mut self) {
        self.send_cmd(DesktopInputCommand::ReleaseAll, false);
    }

    /// Gracefully release held keys and stop the background input worker thread.
    pub fn shutdown(&mut self) {
        if let Some(cancel_tx) = self.portal_cancel_tx.take() {
            let _ = cancel_tx.send(true);
        }
        if let Some(queue) = self.queue.take() {
            queue.request_shutdown();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DesktopInputInjector {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Convert an `HMD -> PC` mouse wheel axis value (`InputDeviceEvent { keycode: 0, relative.z != 1 }`)
/// into logical wheel detents (`1.0` = 120 Windows wheel units).
///
/// Matches the official desktop receiver scaling curve:
/// `win_delta = round_away_from_zero(copysign(((abs(v) * 10 + 29) / 13) * 30, v))`
/// divided by `120.0` units per detent.
fn convert_hmd_mouse_wheel_axis_to_detents(value: f32) -> f32 {
    if !value.is_finite() || value == 0.0 {
        return 0.0;
    }
    let scaled = ((((value.abs() * 10.0) + 29.0) / 13.0) * 30.0).copysign(value);
    let win_delta = if scaled > 0.0 {
        scaled.ceil()
    } else {
        scaled.floor()
    };
    win_delta / SCROLL_VALUE120_PER_DETENT
}
