//! Pure Linux `evdev` on-demand PC-to-HMD host keyboard & mouse capture (`HostInputCapture`).
//!
//! Architecture (Scheme B — zero Wayland overlay / pointer lock / Portal InputCapture):
//! - Scans `/dev/input/event*` and watches `/dev/input` via Linux `inotify` for hotplug and
//!   permission updates (`IN_CREATE | IN_ATTRIB | IN_MOVED_TO | IN_DELETE`), cleanly unloading
//!   nodes on `ENODEV`.
//! - Strictly excludes `pico-rs`'s own `/dev/uinput` virtual input device via dual filtering:
//!   `(st_dev, st_ino)` registration AND `EVIOCGID` (`0x2d40:0x0001`) / `EVIOCGNAME`.
//! - Compatible with `keyd` and similar remapping daemons: never filters out `BUS_VIRTUAL`;
//!   silently skips underlying physical devices whose `EVIOCGRAB(1)` returns `-EBUSY`, binding
//!   `keyd virtual pointer` / `keyd virtual keyboard` and any non-grabbed physical devices.
//! - **State A (`LocalDesktop`, `pch_active == false`)**: NEVER calls `EVIOCGRAB(1)`. Physical
//!   mouse and keyboard pass 100% natively through kernel `libinput`. While desktop streaming is
//!   active, monitors physical mouse relative deltas read-only against the real-time compositor
//!   cursor position and multi-monitor layout; only triggers `EdgePushTriggered` when hugging a
//!   true outer boundary (excluding internal multi-monitor seams) with zero mouse buttons down
//!   (verified via tracked state + `EVIOCGKEY`) and sustained outward push `>= 48px` within `200ms`.
//! - **State B (`ActivePch`, `pch_active == true`)**: Acquires mouse `EVIOCGRAB(1)` only once
//!   `EVIOCGKEY` confirms no mouse buttons are pressed, forwarding physical relative motion,
//!   buttons, and coalesced wheel events to the headset. Leaves keyboards UNGRABBED by default
//!   (`kbd_forward_on == false`), passively monitoring `Ctrl + Alt + K` at the kernel evdev layer;
//!   acquires keyboard `EVIOCGRAB(1)` ONLY while `kbd_forward_on == true` (after verifying no
//!   held keys via `EVIOCGKEY`) and releases immediately on `kbd_forward_off` or any exit path.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr};
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pico_protocol::input::PICO_WHEEL_UNITS_PER_DETENT;
use pico_protocol::input::evdev::{
    BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, BTN_TASK, KEY_A, KEY_ENTER, KEY_K,
    KEY_LEFTALT, KEY_LEFTCTRL, KEY_RIGHTALT, KEY_RIGHTCTRL,
};
use pico_protocol::messages::{InputDeviceEvent, InputDeviceType, MOUSE_MOVE_KEYCODE};
use tokio::sync::mpsc as tokio_mpsc;

use crate::desktop_input::{
    SELF_UINPUT_NAME, SELF_UINPUT_PRODUCT, SELF_UINPUT_VENDOR, snapshot_self_uinput_inodes,
};

// =============================================================================
// Linux UAPI `<linux/input.h>` / `<linux/input-event-codes.h>` constants
// =============================================================================

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;

pub const SYN_REPORT: u16 = 0x00;

pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;
pub const REL_WHEEL_HI_RES: u16 = 0x0b;
pub const REL_HWHEEL_HI_RES: u16 = 0x0c;

const HI_RES_WHEEL_UNITS_PER_DETENT: f32 = 120.0;
const EVDEV_KEY_BITS_BYTES: usize = 96; // covers codes 0..=767 (KEY_MAX = 0x2ff = 767)
const EVDEV_REL_BITS_BYTES: usize = 4; // covers REL_MAX = 0x0f
const EVDEV_EV_BITS_BYTES: usize = 4; // covers EV_MAX = 0x1f

// Exact ioctl request codes per Linux `<linux/input.h>` on x86_64 / aarch64.
const EVIOCGID: libc::Ioctl = 0x8008_4502;
const EVIOCGNAME_256: libc::Ioctl = 0x8100_4506;
const EVIOCGKEY_96: libc::Ioctl = 0x8060_4518;
const EVIOCGBIT_EV_4: libc::Ioctl = 0x8004_4520;
const EVIOCGBIT_KEY_96: libc::Ioctl = 0x8060_4521;
const EVIOCGBIT_REL_4: libc::Ioctl = 0x8004_4522;
const EVIOCGRAB: libc::Ioctl = 0x4004_4590;

/// Default outer-boundary proximity tolerance in pixels.
pub const DEFAULT_EDGE_TOLERANCE_PX: i32 = 2;
/// Default sliding window for sustained outward edge push accumulation.
pub const DEFAULT_EDGE_PUSH_WINDOW: Duration = Duration::from_millis(200);
/// Default sustained outward push distance (raw physical counts/pixels) to enter PCH.
pub const DEFAULT_EDGE_PUSH_THRESHOLD_PX: i32 = 48;
/// Default post-exit edge re-entry debounce window to absorb exit inertia.
pub const DEFAULT_EDGE_REENTRY_COOLDOWN: Duration = Duration::from_millis(400);

// =============================================================================
// Public Types, Events, Commands & Split Priority Event Channels
// =============================================================================

/// Outer screen boundary direction for edge-push PCH activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OuterScreenEdge {
    Left,
    Right,
    Top,
    Bottom,
}

impl OuterScreenEdge {
    pub const ALL: [Self; 4] = [Self::Left, Self::Right, Self::Top, Self::Bottom];
}

/// Multi-monitor display rectangle used to distinguish outer desktop boundaries from internal seams.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayRect {
    pub display_id: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Latest known compositor cursor hotspot position in output buffer coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCursorPosition {
    pub display_id: String,
    pub x: i32,
    pub y: i32,
    pub output_width: u32,
    pub output_height: u32,
}

/// Thread-safe latest cursor position mailbox shared between desktop capture observers and `evdev`.
#[derive(Clone, Debug, Default)]
pub struct SharedCursorPosition {
    inner: Arc<Mutex<Option<HostCursorPosition>>>,
}

impl SharedCursorPosition {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&self, pos: HostCursorPosition) {
        if pos.output_width == 0 || pos.output_height == 0 {
            return;
        }
        match self.inner.lock() {
            Ok(mut guard) => *guard = Some(pos),
            Err(poisoned) => *poisoned.into_inner() = Some(pos),
        }
    }

    pub fn clear_display(&self, display_id: &str) {
        let clear = |guard: &mut Option<HostCursorPosition>| {
            if guard
                .as_ref()
                .is_some_and(|p| p.display_id.as_str() == display_id)
            {
                *guard = None;
            }
        };
        match self.inner.lock() {
            Ok(mut guard) => clear(&mut guard),
            Err(poisoned) => clear(&mut poisoned.into_inner()),
        }
    }

    pub fn clear(&self) {
        match self.inner.lock() {
            Ok(mut guard) => *guard = None,
            Err(poisoned) => *poisoned.into_inner() = None,
        }
    }

    pub fn snapshot(&self) -> Option<HostCursorPosition> {
        match self.inner.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

/// Screen edge entry metadata produced by sustained outer-edge push detection.
#[derive(Clone, Debug, PartialEq)]
pub struct EdgeEntryInfo {
    pub display_id: String,
    pub norm_x: f32,
    pub norm_y: f32,
    pub edge: OuterScreenEdge,
}

/// Selected runtime host input capture backend tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostInputCaptureTier {
    LinuxEvdev,
    Custom,
}

impl HostInputCaptureTier {
    pub const fn backend_name(self) -> &'static str {
        match self {
            Self::LinuxEvdev => "Linux evdev (/dev/input)",
            Self::Custom => "Custom Host Input Capture",
        }
    }
}

/// Reason why an active or handshaking host input capture session deactivated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostCaptureDeactivateReason {
    ShortcutToggle,
    RemoteRequested,
    ModeDisabled,
    SessionEnded,
    HandoverTimeout,
    BackendUnavailable,
}

/// Asynchronous events emitted by `HostInputCapture` back to `DaemonCore`.
#[derive(Clone, Debug, PartialEq)]
pub enum HostInputCaptureEvent {
    BackendReady {
        tier: HostInputCaptureTier,
        backend_name: String,
    },
    BackendUnavailable {
        reason: String,
    },
    /// Sustained outward physical mouse push against a 2D desktop outer boundary triggered
    /// PC-initiated PCH entry; mouse `EVIOCGRAB(1)` is now active and subsequent mouse deltas /
    /// buttons / wheel events are delivered as `InputDevice` events for FIFO handover buffering.
    EdgePushTriggered(EdgeEntryInfo),
    /// Keyboard forwarding transitioned `on -> off` while remaining in State B (`PCHActive`):
    /// keyboard `EVIOCGRAB(0)` has been released and any held forwarded keys are drained here.
    KeyboardForwardStopped {
        released_keys: Vec<InputDeviceEvent>,
    },
    /// Active or handshaking capture ended; all `EVIOCGRAB(0)` locks have been released.
    Deactivated {
        reason: HostCaptureDeactivateReason,
        released_buttons: Vec<InputDeviceEvent>,
        released_keys: Vec<InputDeviceEvent>,
        emit_keyboard_reset: bool,
        emit_pch_inactive: bool,
    },
    InputDevice(InputDeviceEvent),
}

/// Control commands sent from `DaemonCore` to the `HostInputCapture` worker thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostInputCaptureCommand {
    /// Enable or disable passive outer-edge push detection (enabled ONLY during desktop streaming
    /// in State A, never in VR stereo mode).
    ConfigureEdgePush {
        enabled: bool,
    },
    /// Update the 2D multi-monitor display layout used to identify outer edges vs internal seams.
    UpdateDisplayLayout(Vec<DisplayRect>),
    /// Enter State B (`PCHActive == true`): acquire mouse `EVIOCGRAB(1)` once button-free, and
    /// grab keyboards only if `keyboard_forward == true`.
    EnterPch {
        keyboard_forward: bool,
    },
    /// Toggle keyboard `EVIOCGRAB(1)` / forwarding while already in State B (`kbd_forward_on/off`).
    SetKeyboardForward(bool),
    /// Exit State B or Handshaking back to State A: release all `EVIOCGRAB(0)`, drain held
    /// buttons/keys, reset edge-push accumulator, and arm post-exit cooldown.
    ExitPch {
        remote_initiated: bool,
        reason: HostCaptureDeactivateReason,
    },
    Shutdown,
}

/// Callback sink used by backends to deliver events into `DaemonCore` (or test recorders).
pub trait HostInputEventSink: Send + Sync {
    fn emit(&self, event: HostInputCaptureEvent);
}

/// Returns `true` only for high-frequency relative pointer motion events that are safe to coalesce
/// under channel backpressure. Control transitions, buttons, wheel, and keyboard events are always
/// critical and never dropped.
pub fn is_droppable_host_capture_event(event: &HostInputCaptureEvent) -> bool {
    matches!(
        event,
        HostInputCaptureEvent::InputDevice(ev)
            if ev.device_type == InputDeviceType::Mouse.as_i32()
                && ev.keycode == MOUSE_MOVE_KEYCODE
    )
}

/// Coalescing latest-motion slot shared between [`SplitHostInputEventSink`] and the consumer task.
///
/// Consecutive relative mouse moves accumulate `(dx, dy)` so zero displacement is lost under load.
#[derive(Debug, Default)]
pub struct LatestHostMotionSlot {
    pending: Mutex<Option<(f32, f32)>>,
}

impl LatestHostMotionSlot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_relative(&self, dx: f32, dy: f32) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let mut guard = match self.pending.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some((px, py)) = guard.as_mut() {
            *px += dx;
            *py += dy;
        } else {
            *guard = Some((dx, dy));
        }
    }

    pub fn take_event(&self) -> Option<InputDeviceEvent> {
        let mut guard = match self.pending.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let (dx, dy) = guard.take()?;
        if dx == 0.0 && dy == 0.0 {
            return None;
        }
        Some(InputDeviceEvent::mouse_move_relative(dx, dy))
    }

    pub fn clear(&self) {
        match self.pending.lock() {
            Ok(mut g) => *g = None,
            Err(poisoned) => *poisoned.into_inner() = None,
        }
    }
}

/// Split-channel event sink ensuring critical control / button / wheel / keyboard events can never
/// be starved or dropped by bursts of high-frequency relative mouse motion.
#[derive(Clone)]
pub struct SplitHostInputEventSink {
    critical_tx: tokio_mpsc::UnboundedSender<HostInputCaptureEvent>,
    motion_slot: Arc<LatestHostMotionSlot>,
    motion_notify_tx: tokio_mpsc::Sender<()>,
}

impl SplitHostInputEventSink {
    pub fn send(&self, event: HostInputCaptureEvent) {
        if let HostInputCaptureEvent::InputDevice(ref ev) = event
            && is_droppable_host_capture_event(&event)
        {
            if let Some(rel) = ev.relative {
                self.motion_slot.push_relative(rel.x, rel.y);
                let _ = self.motion_notify_tx.try_send(());
            }
            return;
        }
        if matches!(
            event,
            HostInputCaptureEvent::Deactivated { .. }
                | HostInputCaptureEvent::BackendUnavailable { .. }
        ) {
            self.motion_slot.clear();
        }
        let _ = self.critical_tx.send(event);
    }
}

impl HostInputEventSink for SplitHostInputEventSink {
    fn emit(&self, event: HostInputCaptureEvent) {
        self.send(event);
    }
}

impl HostInputEventSink for mpsc::Sender<HostInputCaptureEvent> {
    fn emit(&self, event: HostInputCaptureEvent) {
        let _ = self.send(event);
    }
}

/// Create paired critical-unbounded + coalesced-motion channels for `HostInputCapture -> DaemonCore`.
pub fn new_split_host_input_event_channels(
    motion_notify_capacity: usize,
) -> (
    SplitHostInputEventSink,
    tokio_mpsc::UnboundedReceiver<HostInputCaptureEvent>,
    tokio_mpsc::Receiver<()>,
    Arc<LatestHostMotionSlot>,
) {
    let (critical_tx, critical_rx) = tokio_mpsc::unbounded_channel();
    let (motion_notify_tx, motion_notify_rx) = tokio_mpsc::channel(motion_notify_capacity.max(1));
    let motion_slot = Arc::new(LatestHostMotionSlot::new());
    let sink = SplitHostInputEventSink {
        critical_tx,
        motion_slot: Arc::clone(&motion_slot),
        motion_notify_tx,
    };
    (sink, critical_rx, motion_notify_rx, motion_slot)
}

/// Custom test/mock backend trait for deterministic `DaemonCore` / `runtime` E2E tests.
pub trait CustomHostCaptureBackend: Send + 'static {
    fn backend_name(&self) -> String {
        HostInputCaptureTier::Custom.backend_name().to_owned()
    }
    fn on_attach_sink(&mut self, _sink: Arc<dyn HostInputEventSink>) {}
    fn on_configure_edge_push(&mut self, _enabled: bool) {}
    fn on_update_display_layout(&mut self, _displays: &[DisplayRect]) {}
    fn on_enter_pch(&mut self, _keyboard_forward: bool, _sink: &dyn HostInputEventSink) {}
    fn on_set_keyboard_forward(&mut self, _forward: bool, _sink: &dyn HostInputEventSink) {}
    fn on_exit_pch(
        &mut self,
        _remote_initiated: bool,
        _reason: HostCaptureDeactivateReason,
        _sink: &dyn HostInputEventSink,
    ) {
    }
    fn on_shutdown(&mut self) {}
}

// =============================================================================
// 1. Pure `Ctrl + Alt + K` Shortcut Escape Tracker & Held Key/Button Guards
// =============================================================================

/// Action returned by [`ShortcutEscapeTracker::on_key`] for each incoming evdev key event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutKeyDecision {
    /// Forward this key event normally when keyboard forwarding is active.
    Forward,
    /// Swallow this key event (do not forward to headset).
    Swallow,
    /// `Ctrl+Alt+K` pressed while PCH engaged: immediately exit capture once and swallow `K`.
    TriggerExit,
}

/// Deterministic tracker for `LeftCtrl`/`RightCtrl` + `LeftAlt`/`RightAlt` + `KEY_K` escape
/// disconnect. Guarantees a single clean exit on press and never triggers on key repeat or
/// modifier release ordering, and never activates capture from State A.
#[derive(Clone, Debug, Default)]
pub struct ShortcutEscapeTracker {
    left_ctrl: bool,
    right_ctrl: bool,
    left_alt: bool,
    right_alt: bool,
    swallowed_k_release: bool,
    exit_latched: bool,
}

impl ShortcutEscapeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn is_ctrl_held(&self) -> bool {
        self.left_ctrl || self.right_ctrl
    }

    pub const fn is_alt_held(&self) -> bool {
        self.left_alt || self.right_alt
    }

    pub fn on_key(
        &mut self,
        evdev_key: u16,
        pressed: bool,
        currently_engaged: bool,
    ) -> ShortcutKeyDecision {
        self.on_key_with_kernel_modifiers(evdev_key, pressed, false, false, currently_engaged)
    }

    /// Process an evdev key press/release while optionally incorporating kernel `EVIOCGKEY`
    /// modifier state (covers modifiers held prior to opening the device).
    pub fn on_key_with_kernel_modifiers(
        &mut self,
        evdev_key: u16,
        pressed: bool,
        kernel_ctrl_held: bool,
        kernel_alt_held: bool,
        currently_engaged: bool,
    ) -> ShortcutKeyDecision {
        match evdev_key {
            KEY_LEFTCTRL => {
                self.left_ctrl = pressed;
                if !pressed
                    && !self.is_ctrl_held()
                    && !self.is_alt_held()
                    && !self.swallowed_k_release
                {
                    self.exit_latched = false;
                }
                return ShortcutKeyDecision::Forward;
            }
            KEY_RIGHTCTRL => {
                self.right_ctrl = pressed;
                if !pressed
                    && !self.is_ctrl_held()
                    && !self.is_alt_held()
                    && !self.swallowed_k_release
                {
                    self.exit_latched = false;
                }
                return ShortcutKeyDecision::Forward;
            }
            KEY_LEFTALT => {
                self.left_alt = pressed;
                if !pressed
                    && !self.is_ctrl_held()
                    && !self.is_alt_held()
                    && !self.swallowed_k_release
                {
                    self.exit_latched = false;
                }
                return ShortcutKeyDecision::Forward;
            }
            KEY_RIGHTALT => {
                self.right_alt = pressed;
                if !pressed
                    && !self.is_ctrl_held()
                    && !self.is_alt_held()
                    && !self.swallowed_k_release
                {
                    self.exit_latched = false;
                }
                return ShortcutKeyDecision::Forward;
            }
            KEY_K => {
                let ctrl_held = self.is_ctrl_held() || kernel_ctrl_held;
                let alt_held = self.is_alt_held() || kernel_alt_held;
                if pressed {
                    if self.exit_latched || self.swallowed_k_release {
                        self.swallowed_k_release = true;
                        return ShortcutKeyDecision::Swallow;
                    }
                    if ctrl_held && alt_held {
                        self.swallowed_k_release = true;
                        if currently_engaged {
                            self.exit_latched = true;
                            return ShortcutKeyDecision::TriggerExit;
                        }
                        return ShortcutKeyDecision::Swallow;
                    }
                } else if self.swallowed_k_release {
                    self.swallowed_k_release = false;
                    if !self.is_ctrl_held() && !self.is_alt_held() {
                        self.exit_latched = false;
                    }
                    return ShortcutKeyDecision::Swallow;
                }
                return ShortcutKeyDecision::Forward;
            }
            _ => {}
        }
        ShortcutKeyDecision::Forward
    }

    pub fn reset_modifiers(&mut self) {
        self.left_ctrl = false;
        self.right_ctrl = false;
        self.left_alt = false;
        self.right_alt = false;
    }

    pub fn clear_exit_latch(&mut self) {
        self.exit_latched = false;
        self.swallowed_k_release = false;
    }
}

/// Tracks mouse buttons forwarded to the headset so every held button is cleanly released on exit.
#[derive(Clone, Debug, Default)]
struct ForwardedButtonsGuard {
    pressed_evdev_buttons: BTreeSet<u32>,
}

impl ForwardedButtonsGuard {
    fn is_pressed(&self, evdev_button: u32) -> bool {
        self.pressed_evdev_buttons.contains(&evdev_button)
    }

    fn record(&mut self, evdev_button: u32, pressed: bool) {
        if pressed {
            self.pressed_evdev_buttons.insert(evdev_button);
        } else {
            self.pressed_evdev_buttons.remove(&evdev_button);
        }
    }

    fn drain_release_events(&mut self) -> Vec<InputDeviceEvent> {
        let buttons = std::mem::take(&mut self.pressed_evdev_buttons);
        buttons
            .into_iter()
            .filter_map(|btn| InputDeviceEvent::mouse_button_evdev(btn, false))
            .collect()
    }
}

/// Tracks evdev keyboard keys forwarded to the headset so every held key is cleanly released.
#[derive(Clone, Debug, Default)]
struct ForwardedKeysGuard {
    pressed_evdev_keys: BTreeSet<u16>,
}

impl ForwardedKeysGuard {
    fn is_pressed(&self, evdev_key: u16) -> bool {
        self.pressed_evdev_keys.contains(&evdev_key)
    }

    fn record(&mut self, evdev_key: u16, pressed: bool) {
        if pressed {
            self.pressed_evdev_keys.insert(evdev_key);
        } else {
            self.pressed_evdev_keys.remove(&evdev_key);
        }
    }

    fn drain_release_events(&mut self) -> Vec<InputDeviceEvent> {
        let keys = std::mem::take(&mut self.pressed_evdev_keys);
        keys.into_iter()
            .map(|key| InputDeviceEvent::keyboard_uinput(key, false))
            .collect()
    }
}

// =============================================================================
// 2. Pure Multi-Monitor Outer-Edge Sustained Push Detector
// =============================================================================

/// Detects intentional outward mouse push against an exterior 2D multi-monitor boundary while
/// completely ignoring internal multi-monitor seams, active button drags, and brief bumps.
#[derive(Clone, Debug)]
pub struct EdgePushDetector {
    displays: Vec<DisplayRect>,
    tolerance_px: i32,
    window: Duration,
    threshold_px: i32,
    cooldown: Duration,
    active_display_id: Option<String>,
    active_edge: Option<OuterScreenEdge>,
    accumulated_px: i32,
    window_start: Option<Instant>,
    cooldown_until: Option<Instant>,
}

impl Default for EdgePushDetector {
    fn default() -> Self {
        Self::new(
            DEFAULT_EDGE_TOLERANCE_PX,
            DEFAULT_EDGE_PUSH_WINDOW,
            DEFAULT_EDGE_PUSH_THRESHOLD_PX,
            DEFAULT_EDGE_REENTRY_COOLDOWN,
        )
    }
}

impl EdgePushDetector {
    pub fn new(tolerance_px: i32, window: Duration, threshold_px: i32, cooldown: Duration) -> Self {
        Self {
            displays: Vec::new(),
            tolerance_px: tolerance_px.max(0),
            window,
            threshold_px: threshold_px.max(1),
            cooldown,
            active_display_id: None,
            active_edge: None,
            accumulated_px: 0,
            window_start: None,
            cooldown_until: None,
        }
    }

    pub fn set_displays(&mut self, displays: Vec<DisplayRect>) {
        self.displays = displays;
    }

    pub fn reset_accumulator(&mut self) {
        self.active_display_id = None;
        self.active_edge = None;
        self.accumulated_px = 0;
        self.window_start = None;
    }

    pub fn arm_cooldown_at(&mut self, now: Instant) {
        self.reset_accumulator();
        if !self.cooldown.is_zero() {
            self.cooldown_until = Some(now + self.cooldown);
        }
    }

    pub fn in_cooldown_at(&self, now: Instant) -> bool {
        self.cooldown_until.is_some_and(|until| now < until)
    }

    /// Returns `true` if another display adjoins `current` along `edge` at the cursor's
    /// orthogonal coordinate, meaning this edge point is an internal multi-monitor seam.
    pub fn is_internal_seam(
        displays: &[DisplayRect],
        current: &DisplayRect,
        edge: OuterScreenEdge,
        norm_x: f32,
        norm_y: f32,
        seam_tolerance_px: i32,
    ) -> bool {
        if displays.len() <= 1 {
            return false;
        }
        let tol = f64::from(seam_tolerance_px.max(1));
        let cx0 = i64::from(current.x);
        let cy0 = i64::from(current.y);
        let cw = i64::from(current.width.max(1));
        let ch = i64::from(current.height.max(1));
        let cx1 = cx0 + cw;
        let cy1 = cy0 + ch;
        let gx = cx0 as f64 + f64::from(norm_x.clamp(0.0, 1.0)) * (cw as f64);
        let gy = cy0 as f64 + f64::from(norm_y.clamp(0.0, 1.0)) * (ch as f64);

        for other in displays {
            if other.display_id == current.display_id {
                continue;
            }
            let ox0 = i64::from(other.x);
            let oy0 = i64::from(other.y);
            let ox1 = ox0 + i64::from(other.width.max(1));
            let oy1 = oy0 + i64::from(other.height.max(1));

            let adjacent = match edge {
                OuterScreenEdge::Left => {
                    (ox1 - cx0).abs() as f64 <= tol
                        && gy >= (oy0 as f64) - tol
                        && gy <= (oy1 as f64) + tol
                }
                OuterScreenEdge::Right => {
                    (ox0 - cx1).abs() as f64 <= tol
                        && gy >= (oy0 as f64) - tol
                        && gy <= (oy1 as f64) + tol
                }
                OuterScreenEdge::Top => {
                    (oy1 - cy0).abs() as f64 <= tol
                        && gx >= (ox0 as f64) - tol
                        && gx <= (ox1 as f64) + tol
                }
                OuterScreenEdge::Bottom => {
                    (oy0 - cy1).abs() as f64 <= tol
                        && gx >= (ox0 as f64) - tol
                        && gx <= (ox1 as f64) + tol
                }
            };
            if adjacent {
                return true;
            }
        }
        false
    }

    /// Feed a physical mouse relative movement `(dx, dy)` in State A. Returns `Some(EdgeEntryInfo)`
    /// once sustained outward push on a non-seam outer boundary reaches `threshold_px` within
    /// `window` with zero mouse buttons pressed.
    pub fn on_relative_motion(
        &mut self,
        dx: i32,
        dy: i32,
        cursor: Option<&HostCursorPosition>,
        any_button_pressed: bool,
        now: Instant,
    ) -> Option<EdgeEntryInfo> {
        if any_button_pressed || self.in_cooldown_at(now) {
            self.reset_accumulator();
            return None;
        }
        let Some(pos) = cursor else {
            self.reset_accumulator();
            return None;
        };
        if pos.output_width == 0 || pos.output_height == 0 {
            self.reset_accumulator();
            return None;
        }

        let max_x = pos.output_width.saturating_sub(1) as i32;
        let max_y = pos.output_height.saturating_sub(1) as i32;
        let tol = self.tolerance_px;

        // Cursor must sit within the display's bounds (allowing slight compositor rounding up to +tol).
        if pos.x < -tol || pos.x > max_x + tol + 1 || pos.y < -tol || pos.y > max_y + tol + 1 {
            self.reset_accumulator();
            return None;
        }

        let norm_x = (pos.x.clamp(0, max_x) as f32) / (max_x.max(1) as f32);
        let norm_y = (pos.y.clamp(0, max_y) as f32) / (max_y.max(1) as f32);

        let current_rect = self
            .displays
            .iter()
            .find(|d| d.display_id == pos.display_id)
            .cloned();

        let outer_flags = {
            let check = |edge: OuterScreenEdge| -> bool {
                let hugging = match edge {
                    OuterScreenEdge::Left => pos.x <= tol,
                    OuterScreenEdge::Right => pos.x >= max_x - tol,
                    OuterScreenEdge::Top => pos.y <= tol,
                    OuterScreenEdge::Bottom => pos.y >= max_y - tol,
                };
                if !hugging {
                    return false;
                }
                match current_rect.as_ref() {
                    Some(rect) => !Self::is_internal_seam(
                        &self.displays,
                        rect,
                        edge,
                        norm_x,
                        norm_y,
                        tol.max(2),
                    ),
                    None => true,
                }
            };
            [
                check(OuterScreenEdge::Left),
                check(OuterScreenEdge::Right),
                check(OuterScreenEdge::Top),
                check(OuterScreenEdge::Bottom),
            ]
        };
        let is_outer = |edge: OuterScreenEdge| -> bool {
            match edge {
                OuterScreenEdge::Left => outer_flags[0],
                OuterScreenEdge::Right => outer_flags[1],
                OuterScreenEdge::Top => outer_flags[2],
                OuterScreenEdge::Bottom => outer_flags[3],
            }
        };

        // If already tracking an edge and the user pulls inward on that axis, immediately clear.
        if let Some(tracked) = self.active_edge {
            let pulled_inward = match tracked {
                OuterScreenEdge::Left => dx > 0,
                OuterScreenEdge::Right => dx < 0,
                OuterScreenEdge::Top => dy > 0,
                OuterScreenEdge::Bottom => dy < 0,
            };
            if pulled_inward || !is_outer(tracked) {
                self.reset_accumulator();
            }
        }

        // Select the outer edge receiving the largest positive outward push in this motion step.
        let mut best: Option<(OuterScreenEdge, i32)> = None;
        for edge in OuterScreenEdge::ALL {
            if !is_outer(edge) {
                continue;
            }
            let outward = match edge {
                OuterScreenEdge::Left => -dx,
                OuterScreenEdge::Right => dx,
                OuterScreenEdge::Top => -dy,
                OuterScreenEdge::Bottom => dy,
            };
            if outward > 0 && best.is_none_or(|(_, best_push)| outward > best_push) {
                best = Some((edge, outward));
            }
        }

        let (edge, push_px) = best?;

        let window_expired = self
            .window_start
            .is_none_or(|start| now.saturating_duration_since(start) > self.window);
        let display_changed = self.active_display_id.as_deref() != Some(pos.display_id.as_str());
        if self.active_edge != Some(edge) || display_changed || window_expired {
            self.active_display_id = Some(pos.display_id.clone());
            self.active_edge = Some(edge);
            self.window_start = Some(now);
            self.accumulated_px = push_px;
        } else {
            self.accumulated_px = self.accumulated_px.saturating_add(push_px);
        }

        if self.accumulated_px >= self.threshold_px {
            self.reset_accumulator();
            let (entry_x, entry_y) = match edge {
                OuterScreenEdge::Left => (0.0, norm_y),
                OuterScreenEdge::Right => (1.0, norm_y),
                OuterScreenEdge::Top => (norm_x, 0.0),
                OuterScreenEdge::Bottom => (norm_x, 1.0),
            };
            return Some(EdgeEntryInfo {
                display_id: pos.display_id.clone(),
                norm_x: entry_x,
                norm_y: entry_y,
                edge,
            });
        }
        None
    }
}

// =============================================================================
// 3. Evdev Device Abstraction, Capability Classification & Self-Exclusion
// =============================================================================

/// Hardware identity matching Linux `struct input_id` (`EVIOCGID`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvdevInputId {
    pub bustype: u16,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
}

/// Discovered evdev node metadata & probed capabilities.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvdevDeviceInfo {
    pub path: String,
    pub st_dev: u64,
    pub st_ino: u64,
    pub id: EvdevInputId,
    pub name: String,
    pub is_mouse: bool,
    pub is_keyboard: bool,
    pub has_rel_wheel_hi_res: bool,
    pub has_rel_hwheel_hi_res: bool,
}

/// Raw Linux input event payload (`struct input_event` minus timestamp).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawEvdevEvent {
    pub type_: u16,
    pub code: u16,
    pub value: i32,
}

/// Outcome of calling `EVIOCGRAB` on a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvdevGrabResult {
    Acquired,
    /// Returned `-EBUSY`: another daemon (e.g. `keyd`) holds exclusive grab; skip silently.
    Busy,
    /// Device disconnected (`-ENODEV`).
    Disconnected,
    /// Other OS error (`errno`).
    Error(i32),
}

/// Hotplug notification from `inotify` (or injectable test channel).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvdevHotplugEvent {
    AddedOrChanged(String),
    Removed(String),
}

/// Single open evdev device handle (implemented by real Linux `OwnedFd` and test mocks).
pub trait EvdevDeviceHandle: Send {
    fn info(&self) -> &EvdevDeviceInfo;
    fn raw_fd(&self) -> Option<RawFd> {
        None
    }
    /// Non-blocking drain of pending events. Returns `Err(libc::ENODEV)` on unplug.
    fn read_events(&mut self, out: &mut Vec<RawEvdevEvent>) -> Result<(), i32>;
    /// Acquire (`grab = true`) or release (`grab = false`) exclusive `EVIOCGRAB`.
    fn set_grab(&mut self, grab: bool) -> EvdevGrabResult;
    /// Query currently pressed key/button codes via `EVIOCGKEY`.
    fn query_pressed_keys(&self) -> Result<Vec<u16>, i32>;
}

/// System abstraction for scanning and opening evdev nodes (implemented by real Linux `/dev/input`
/// in production and by deterministic in-memory mocks in tests).
pub trait EvdevSystem: Send + 'static {
    fn scan_device_paths(&mut self) -> Vec<String>;
    fn open_device(&mut self, path: &str) -> Result<Box<dyn EvdevDeviceHandle>, i32>;
    /// Optional extra `(st_dev, st_ino)` pairs to exclude (in addition to live `uinput` registry).
    fn extra_excluded_inodes(&self) -> BTreeSet<(u64, u64)> {
        BTreeSet::new()
    }
}

/// Test bit `bit` in a Linux `EVIOCGBIT` / `EVIOCGKEY` byte slice.
#[inline]
pub fn test_evdev_bit(bits: &[u8], bit: usize) -> bool {
    let byte_idx = bit / 8;
    let mask = 1u8 << (bit % 8);
    bits.get(byte_idx).is_some_and(|&b| (b & mask) != 0)
}

/// Set bit `bit` in a byte slice (helper for capability classification & tests).
#[inline]
pub fn set_evdev_bit(bits: &mut [u8], bit: usize) {
    let byte_idx = bit / 8;
    let mask = 1u8 << (bit % 8);
    if let Some(slot) = bits.get_mut(byte_idx) {
        *slot |= mask;
    }
}

/// Classify an evdev node's mouse & keyboard capabilities from `EVIOCGBIT` bitmasks.
///
/// Accurately handles standard mice, compound macro mice (e.g. Logitech G502), `keyd virtual
/// pointer`, and `keyd virtual keyboard`, while filtering out power buttons, audio jack switches,
/// consumer controls, and WMI hotkey pseudo-devices.
pub fn classify_evdev_capabilities(
    ev_bits: &[u8],
    key_bits: &[u8],
    rel_bits: &[u8],
) -> (bool, bool, bool, bool) {
    let has_ev_key = test_evdev_bit(ev_bits, usize::from(EV_KEY));
    let has_ev_rel = test_evdev_bit(ev_bits, usize::from(EV_REL));

    let has_rel_xy = has_ev_rel
        && test_evdev_bit(rel_bits, usize::from(REL_X))
        && test_evdev_bit(rel_bits, usize::from(REL_Y));
    let has_mouse_btn = has_ev_key
        && (test_evdev_bit(key_bits, BTN_LEFT as usize)
            || test_evdev_bit(key_bits, BTN_RIGHT as usize)
            || test_evdev_bit(key_bits, BTN_MIDDLE as usize)
            || test_evdev_bit(key_bits, BTN_SIDE as usize)
            || test_evdev_bit(key_bits, BTN_EXTRA as usize));
    let is_mouse = has_rel_xy && has_mouse_btn;

    let has_kbd_keys = has_ev_key
        && test_evdev_bit(key_bits, usize::from(KEY_A))
        && test_evdev_bit(key_bits, usize::from(KEY_K))
        && test_evdev_bit(key_bits, usize::from(KEY_ENTER))
        && (test_evdev_bit(key_bits, usize::from(KEY_LEFTCTRL))
            || test_evdev_bit(key_bits, usize::from(KEY_RIGHTCTRL)))
        && (test_evdev_bit(key_bits, usize::from(KEY_LEFTALT))
            || test_evdev_bit(key_bits, usize::from(KEY_RIGHTALT)));
    let is_keyboard = has_kbd_keys;

    let has_rel_wheel_hi_res =
        has_ev_rel && test_evdev_bit(rel_bits, usize::from(REL_WHEEL_HI_RES));
    let has_rel_hwheel_hi_res =
        has_ev_rel && test_evdev_bit(rel_bits, usize::from(REL_HWHEEL_HI_RES));

    (
        is_mouse,
        is_keyboard,
        has_rel_wheel_hi_res,
        has_rel_hwheel_hi_res,
    )
}

/// Dual self-virtual-device exclusion check preventing any capture loopback with
/// `DesktopInputInjector`'s `/dev/uinput` device while preserving `keyd` virtual devices.
pub fn is_self_virtual_device(
    info: &EvdevDeviceInfo,
    excluded_inodes: &BTreeSet<(u64, u64)>,
) -> bool {
    if info.st_ino != 0 && excluded_inodes.contains(&(info.st_dev, info.st_ino)) {
        return true;
    }
    if info.id.vendor == SELF_UINPUT_VENDOR && info.id.product == SELF_UINPUT_PRODUCT {
        return true;
    }
    if info.name.trim().eq_ignore_ascii_case(SELF_UINPUT_NAME) {
        return true;
    }
    false
}

#[inline]
const fn is_evdev_mouse_button(code: u16) -> bool {
    let c = code as u32;
    c >= BTN_LEFT && c <= BTN_TASK
}

#[inline]
const fn is_standard_keyboard_key(code: u16) -> bool {
    code >= 1 && code <= 248
}

fn has_pressed_mouse_button(codes: &[u16]) -> bool {
    codes.iter().any(|&c| is_evdev_mouse_button(c))
}

fn has_pressed_keyboard_key(codes: &[u16]) -> bool {
    codes.iter().any(|&c| is_standard_keyboard_key(c))
}

// =============================================================================
// 4. Real Linux `/dev/input/event*` Implementation (Zero `EVIOCGRAB` in Probe/State A)
// =============================================================================

struct RealLinuxEvdevDevice {
    fd: OwnedFd,
    info: EvdevDeviceInfo,
    grabbed: bool,
}

impl RealLinuxEvdevDevice {
    fn open(path: &str) -> Result<Self, i32> {
        let c_path = CString::new(path).map_err(|_| libc::EINVAL)?;
        // SAFETY: `c_path` is a valid NUL-terminated string; read-only non-blocking open.
        let raw_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        // SAFETY: `raw_fd >= 0` is newly opened and exclusively owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) } != 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }

        let mut id = EvdevInputId::default();
        if unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCGID, &raw mut id) } < 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::ENOTTY));
        }

        let mut name_buf = [0u8; 256];
        let name =
            if unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCGNAME_256, name_buf.as_mut_ptr()) } >= 0 {
                let nul = name_buf
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(name_buf.len());
                String::from_utf8_lossy(&name_buf[..nul]).trim().to_owned()
            } else {
                String::new()
            };

        let mut ev_bits = [0u8; EVDEV_EV_BITS_BYTES];
        let mut key_bits = [0u8; EVDEV_KEY_BITS_BYTES];
        let mut rel_bits = [0u8; EVDEV_REL_BITS_BYTES];
        let _ = unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCGBIT_EV_4, ev_bits.as_mut_ptr()) };
        if test_evdev_bit(&ev_bits, usize::from(EV_KEY)) {
            let _ = unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCGBIT_KEY_96, key_bits.as_mut_ptr()) };
        }
        if test_evdev_bit(&ev_bits, usize::from(EV_REL)) {
            let _ = unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCGBIT_REL_4, rel_bits.as_mut_ptr()) };
        }

        let (is_mouse, is_keyboard, has_rel_wheel_hi_res, has_rel_hwheel_hi_res) =
            classify_evdev_capabilities(&ev_bits, &key_bits, &rel_bits);

        Ok(Self {
            fd,
            info: EvdevDeviceInfo {
                path: path.to_owned(),
                st_dev: st.st_dev,
                st_ino: st.st_ino,
                id,
                name,
                is_mouse,
                is_keyboard,
                has_rel_wheel_hi_res,
                has_rel_hwheel_hi_res,
            },
            grabbed: false,
        })
    }
}

impl EvdevDeviceHandle for RealLinuxEvdevDevice {
    fn info(&self) -> &EvdevDeviceInfo {
        &self.info
    }

    fn raw_fd(&self) -> Option<RawFd> {
        Some(self.fd.as_raw_fd())
    }

    fn read_events(&mut self, out: &mut Vec<RawEvdevEvent>) -> Result<(), i32> {
        let mut buf = [libc::input_event {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: 0,
            code: 0,
            value: 0,
        }; 64];
        let ev_size = std::mem::size_of::<libc::input_event>();
        loop {
            // SAFETY: `buf` is a valid aligned array of `libc::input_event` on a non-blocking fd.
            let rc = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    std::mem::size_of_val(&buf),
                )
            };
            if rc > 0 {
                let count = (rc as usize) / ev_size;
                for ev in buf.iter().take(count) {
                    out.push(RawEvdevEvent {
                        type_: ev.type_,
                        code: ev.code,
                        value: ev.value,
                    });
                }
                if count < buf.len() {
                    return Ok(());
                }
            } else if rc == 0 {
                return Err(libc::ENODEV);
            } else {
                let errno = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO);
                if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK {
                    return Ok(());
                }
                if errno == libc::EINTR {
                    continue;
                }
                return Err(errno);
            }
        }
    }

    fn set_grab(&mut self, grab: bool) -> EvdevGrabResult {
        let arg: libc::c_int = i32::from(grab);
        // SAFETY: `self.fd` is an open evdev file descriptor; `EVIOCGRAB` accepts an integer 0/1.
        let rc = unsafe { libc::ioctl(self.fd.as_raw_fd(), EVIOCGRAB, arg) };
        if rc == 0 {
            self.grabbed = grab;
            EvdevGrabResult::Acquired
        } else {
            let errno = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            if errno == libc::EBUSY {
                EvdevGrabResult::Busy
            } else if errno == libc::ENODEV {
                self.grabbed = false;
                EvdevGrabResult::Disconnected
            } else {
                EvdevGrabResult::Error(errno)
            }
        }
    }

    fn query_pressed_keys(&self) -> Result<Vec<u16>, i32> {
        let mut bits = [0u8; EVDEV_KEY_BITS_BYTES];
        // SAFETY: `bits` is a 96-byte writable buffer matching `EVIOCGKEY(96)`.
        let rc = unsafe { libc::ioctl(self.fd.as_raw_fd(), EVIOCGKEY_96, bits.as_mut_ptr()) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        let mut pressed = Vec::new();
        for (byte_idx, &byte) in bits.iter().enumerate() {
            if byte == 0 {
                continue;
            }
            for bit in 0..8 {
                if (byte & (1u8 << bit)) != 0 {
                    let code = (byte_idx * 8 + bit) as u16;
                    pressed.push(code);
                }
            }
        }
        Ok(pressed)
    }
}

impl Drop for RealLinuxEvdevDevice {
    fn drop(&mut self) {
        if self.grabbed {
            let _ = unsafe { libc::ioctl(self.fd.as_raw_fd(), EVIOCGRAB, 0 as libc::c_int) };
            self.grabbed = false;
        }
    }
}

fn scan_event_paths_in_dir(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let fname = entry.file_name();
            let name_str = fname.to_str()?;
            if is_evdev_event_filename(name_str) {
                Some(entry.path().to_string_lossy().into_owned())
            } else {
                None
            }
        })
        .collect();
    paths.sort();
    paths
}

fn is_evdev_event_filename(name: &str) -> bool {
    name.strip_prefix("event")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

struct RealLinuxEvdevSystem {
    dir: PathBuf,
}

impl RealLinuxEvdevSystem {
    fn default_dev_input() -> Self {
        Self {
            dir: PathBuf::from("/dev/input"),
        }
    }
}

impl EvdevSystem for RealLinuxEvdevSystem {
    fn scan_device_paths(&mut self) -> Vec<String> {
        scan_event_paths_in_dir(&self.dir)
    }

    fn open_device(&mut self, path: &str) -> Result<Box<dyn EvdevDeviceHandle>, i32> {
        RealLinuxEvdevDevice::open(path).map(|dev| Box::new(dev) as Box<dyn EvdevDeviceHandle>)
    }
}

/// Pure read-only capability probe: returns `true` iff `/dev/input/event*` contains at least one
/// readable (`O_RDONLY | O_NONBLOCK`) non-self relative-pointer mouse device (`EV_REL` `REL_X`/`REL_Y`).
///
/// NEVER calls `EVIOCGRAB` and immediately closes all probed descriptors.
pub fn probe_evdev_input_capture_available() -> bool {
    let mut sys = RealLinuxEvdevSystem::default_dev_input();
    probe_evdev_input_capture_with_system(&mut sys)
}

/// Injectable read-only capability probe shared by production and isolated tests.
pub fn probe_evdev_input_capture_with_system(sys: &mut dyn EvdevSystem) -> bool {
    let mut excluded = snapshot_self_uinput_inodes();
    excluded.extend(sys.extra_excluded_inodes());
    for path in sys.scan_device_paths() {
        let Ok(dev) = sys.open_device(&path) else {
            continue;
        };
        let info = dev.info();
        if is_self_virtual_device(info, &excluded) {
            continue;
        }
        if info.is_mouse {
            return true;
        }
    }
    false
}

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
struct PendingSynMotion {
    dx: i32,
    dy: i32,
    wheel_v: i32,
    wheel_v_hi_res: i32,
    has_wheel_v_hi_res: bool,
    wheel_h: i32,
    wheel_h_hi_res: i32,
    has_wheel_h_hi_res: bool,
}

impl PendingSynMotion {
    fn is_empty(&self) -> bool {
        self.dx == 0
            && self.dy == 0
            && self.wheel_v == 0
            && self.wheel_v_hi_res == 0
            && self.wheel_h == 0
            && self.wheel_h_hi_res == 0
    }

    fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    fn scroll_detents(&self) -> (f32, f32) {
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

struct TrackedEvdevDevice {
    handle: Box<dyn EvdevDeviceHandle>,
    is_grabbed: bool,
    grab_skipped_busy: bool,
    pending_mouse_grab: bool,
    pending_keyboard_grab: bool,
    local_pressed_buttons: BTreeSet<u32>,
    local_pressed_keys: BTreeSet<u16>,
    syn_motion: PendingSynMotion,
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

    fn info(&self) -> &EvdevDeviceInfo {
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
    system: Box<dyn EvdevSystem>,
    devices: BTreeMap<String, TrackedEvdevDevice>,
    phase: CapturePhase,
    edge_push_enabled: bool,
    kbd_forward_on: bool,
    edge_push: EdgePushDetector,
    cursor_position: SharedCursorPosition,
    shortcut: ShortcutEscapeTracker,
    forwarded_buttons: ForwardedButtonsGuard,
    forwarded_keys: ForwardedKeysGuard,
    reported_ready: Option<bool>,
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
                tracing::debug!(path, "evdev device disconnected (ENODEV); unloading");
                if self.remove_device(path, sink) {
                    self.reconcile_grabs(sink);
                    self.notify_readiness_if_changed(sink);
                }
            } else {
                tracing::debug!(path, errno, "evdev read error");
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
                tracing::trace!(path, errno, "skipping unreadable evdev node");
                return;
            }
        };
        let info = dev.info();
        if is_self_virtual_device(info, &excluded) {
            tracing::debug!(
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

    fn remove_device(&mut self, path: &str, sink: &dyn HostInputEventSink) -> bool {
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

    fn notify_readiness_if_changed(&mut self, sink: &dyn HostInputEventSink) {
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

    fn any_mouse_button_currently_pressed(&self) -> bool {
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

    fn query_kernel_ctrl_alt_held(&self) -> (bool, bool) {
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

    fn reconcile_grabs(&mut self, sink: &dyn HostInputEventSink) {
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
                    tracing::debug!(path, name = %dev.info().name, "acquired evdev EVIOCGRAB(1)");
                }
                EvdevGrabResult::Busy => {
                    // Underlying physical device already exclusively grabbed (e.g. by keyd):
                    // silently skip without error so keyd's virtual output device is used cleanly.
                    dev.grab_skipped_busy = true;
                    tracing::debug!(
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

    fn release_all_grabs(&mut self) {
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

    fn exit_to_local_desktop(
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

    fn process_raw_event(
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

// =============================================================================
// 6. Real Linux `poll(2)` + `inotify(7)` + `eventfd(2)` Worker Loop
// =============================================================================

struct WakeEventFd {
    fd: OwnedFd,
}

impl WakeEventFd {
    fn new() -> Result<Self, String> {
        // SAFETY: `eventfd` creates a standard non-blocking CLOEXEC event descriptor.
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return Err(format!(
                "eventfd() failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `raw >= 0` is exclusively owned here.
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    fn signal(&self) {
        let one: u64 = 1;
        // SAFETY: writes an 8-byte counter increment to our owned eventfd.
        let _ = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                (&raw const one).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            )
        };
    }

    fn drain(&self) {
        let mut buf: u64 = 0;
        // SAFETY: drains the 8-byte counter from our non-blocking eventfd.
        let _ = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                (&raw mut buf).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            )
        };
    }

    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

struct DevInputInotify {
    fd: OwnedFd,
    dir: PathBuf,
}

impl DevInputInotify {
    fn open(dir: &Path) -> Option<Self> {
        // SAFETY: standard non-blocking CLOEXEC inotify instance.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        // SAFETY: `raw >= 0` is exclusively owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let c_dir = CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mask = libc::IN_CREATE | libc::IN_ATTRIB | libc::IN_MOVED_TO | libc::IN_DELETE;
        // SAFETY: `c_dir` is a valid NUL-terminated path and `fd` is a valid inotify fd.
        let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c_dir.as_ptr(), mask) };
        if wd < 0 {
            return None;
        }
        Some(Self {
            fd,
            dir: dir.to_path_buf(),
        })
    }

    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    fn read_events(&self) -> Vec<EvdevHotplugEvent> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let hdr_size = std::mem::size_of::<libc::inotify_event>();
        loop {
            // SAFETY: non-blocking read into stack buffer from valid inotify fd.
            let rc = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if rc <= 0 {
                break;
            }
            let total = rc as usize;
            let mut offset = 0usize;
            while offset + hdr_size <= total {
                // SAFETY: `buf[offset..offset + hdr_size]` is valid initialized bytes.
                let ev: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast()) };
                let name_len = ev.len as usize;
                let next_offset = offset.saturating_add(hdr_size).saturating_add(name_len);
                if next_offset > total {
                    break;
                }
                if name_len > 0 {
                    let name_bytes = &buf[offset + hdr_size..offset + hdr_size + name_len];
                    let nul = name_bytes
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(name_bytes.len());
                    let os_name = OsStr::from_bytes(&name_bytes[..nul]);
                    if let Some(name_str) = os_name.to_str()
                        && is_evdev_event_filename(name_str)
                    {
                        let full = self.dir.join(name_str).to_string_lossy().into_owned();
                        if (ev.mask & libc::IN_DELETE) != 0 {
                            out.push(EvdevHotplugEvent::Removed(full));
                        } else if (ev.mask
                            & (libc::IN_CREATE | libc::IN_ATTRIB | libc::IN_MOVED_TO))
                            != 0
                        {
                            out.push(EvdevHotplugEvent::AddedOrChanged(full));
                        }
                    }
                }
                offset = next_offset;
            }
        }
        out
    }
}

fn run_linux_evdev_worker(
    mut engine: EvdevCaptureEngine,
    cmd_rx: Receiver<HostInputCaptureCommand>,
    wake: Arc<WakeEventFd>,
    sink: Arc<dyn HostInputEventSink>,
) {
    let inotify = DevInputInotify::open(Path::new("/dev/input"));
    engine.initial_scan(sink.as_ref());

    let mut poll_fds: Vec<libc::pollfd> = Vec::with_capacity(32);
    let mut polled_paths: Vec<String> = Vec::with_capacity(32);

    loop {
        // 1. Drain any pending commands from DaemonCore first.
        while let Ok(cmd) = cmd_rx.try_recv() {
            if engine.handle_command(cmd, Instant::now(), sink.as_ref()) {
                return;
            }
        }

        // 2. Build pollfd set: [0] = wake_eventfd, optional [1] = inotify_fd, [..] = open evdev fds.
        poll_fds.clear();
        polled_paths.clear();
        poll_fds.push(libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        let inotify_idx = inotify.as_ref().map(|ino| {
            let idx = poll_fds.len();
            poll_fds.push(libc::pollfd {
                fd: ino.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });
        let dev_start_idx = poll_fds.len();
        for (path, dev) in &engine.devices {
            if let Some(fd) = dev.handle.raw_fd() {
                poll_fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                polled_paths.push(path.clone());
            }
        }

        // SAFETY: `poll_fds` contains valid open file descriptors owned by this thread or `wake`.
        let rc = unsafe { libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as libc::nfds_t, 500) };
        if rc < 0 {
            let errno = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            if errno == libc::EINTR {
                continue;
            }
            tracing::warn!(errno, "evdev poll() error; sleeping briefly");
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        if rc == 0 {
            continue;
        }

        if (poll_fds[0].revents & libc::POLLIN) != 0 {
            wake.drain();
            while let Ok(cmd) = cmd_rx.try_recv() {
                if engine.handle_command(cmd, Instant::now(), sink.as_ref()) {
                    return;
                }
            }
        }

        if let Some(idx) = inotify_idx
            && (poll_fds[idx].revents & libc::POLLIN) != 0
            && let Some(ino) = inotify.as_ref()
        {
            for hp in ino.read_events() {
                engine.handle_hotplug(hp, sink.as_ref());
            }
        }

        let now = Instant::now();
        for (offset, path) in polled_paths.iter().enumerate() {
            let revents = poll_fds[dev_start_idx + offset].revents;
            if revents == 0 {
                continue;
            }
            if (revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                && (revents & libc::POLLIN) == 0
            {
                if engine.remove_device(path, sink.as_ref()) {
                    engine.reconcile_grabs(sink.as_ref());
                    engine.notify_readiness_if_changed(sink.as_ref());
                }
                continue;
            }
            engine.poll_device(path, now, sink.as_ref());
        }
    }
}

fn run_custom_capture_worker(
    mut backend: Box<dyn CustomHostCaptureBackend>,
    cmd_rx: Receiver<HostInputCaptureCommand>,
    sink: Arc<dyn HostInputEventSink>,
) {
    backend.on_attach_sink(Arc::clone(&sink));
    sink.emit(HostInputCaptureEvent::BackendReady {
        tier: HostInputCaptureTier::Custom,
        backend_name: backend.backend_name(),
    });
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            HostInputCaptureCommand::ConfigureEdgePush { enabled } => {
                backend.on_configure_edge_push(enabled);
            }
            HostInputCaptureCommand::UpdateDisplayLayout(displays) => {
                backend.on_update_display_layout(&displays);
            }
            HostInputCaptureCommand::EnterPch { keyboard_forward } => {
                backend.on_enter_pch(keyboard_forward, sink.as_ref());
            }
            HostInputCaptureCommand::SetKeyboardForward(forward) => {
                backend.on_set_keyboard_forward(forward, sink.as_ref());
            }
            HostInputCaptureCommand::ExitPch {
                remote_initiated,
                reason,
            } => {
                backend.on_exit_pch(remote_initiated, reason, sink.as_ref());
            }
            HostInputCaptureCommand::Shutdown => {
                backend.on_shutdown();
                break;
            }
        }
    }
}

// =============================================================================
// 7. Public Worker Handle Owned by `DaemonCore` (`HostInputCapture`)
// =============================================================================

/// Non-blocking handle owned by `DaemonCore` controlling the dedicated `evdev` capture thread.
pub struct HostInputCapture {
    cmd_tx: Option<Sender<HostInputCaptureCommand>>,
    wake: Option<Arc<WakeEventFd>>,
    cursor_position: SharedCursorPosition,
    worker: Option<JoinHandle<()>>,
}

impl HostInputCapture {
    /// Production constructor: spawns the dedicated Linux `evdev` capture worker thread.
    /// Never acquires `EVIOCGRAB` until `EnterPch` or sustained outer-edge push occurs.
    pub fn spawn_auto(
        sink: Arc<dyn HostInputEventSink>,
        cursor_position: SharedCursorPosition,
    ) -> Result<Self, String> {
        let wake = Arc::new(WakeEventFd::new()?);
        let (cmd_tx, cmd_rx) = mpsc::channel::<HostInputCaptureCommand>();
        let engine = EvdevCaptureEngine::new(
            Box::new(RealLinuxEvdevSystem::default_dev_input()),
            cursor_position.clone(),
        );
        let wake_bg = Arc::clone(&wake);
        let worker = thread::Builder::new()
            .name("pico-evdev-cap".to_owned())
            .spawn(move || {
                run_linux_evdev_worker(engine, cmd_rx, wake_bg, sink);
            })
            .map_err(|e| format!("failed to spawn Linux evdev capture worker: {e}"))?;
        Ok(Self {
            cmd_tx: Some(cmd_tx),
            wake: Some(wake),
            cursor_position,
            worker: Some(worker),
        })
    }

    /// Test/integration constructor accepting a custom mock backend (zero real `/dev/input` I/O).
    pub fn spawn_custom(
        backend: Box<dyn CustomHostCaptureBackend>,
        sink: Arc<dyn HostInputEventSink>,
    ) -> Result<Self, String> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<HostInputCaptureCommand>();
        let cursor_position = SharedCursorPosition::new();
        let worker = thread::Builder::new()
            .name("pico-evdev-mock".to_owned())
            .spawn(move || {
                run_custom_capture_worker(backend, cmd_rx, sink);
            })
            .map_err(|e| format!("failed to spawn custom host input capture worker: {e}"))?;
        Ok(Self {
            cmd_tx: Some(cmd_tx),
            wake: None,
            cursor_position,
            worker: Some(worker),
        })
    }

    pub fn cursor_position_handle(&self) -> SharedCursorPosition {
        self.cursor_position.clone()
    }

    fn send(&self, cmd: HostInputCaptureCommand) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(cmd);
        }
        if let Some(wake) = &self.wake {
            wake.signal();
        }
    }

    pub fn configure_edge_push(&self, enabled: bool) {
        self.send(HostInputCaptureCommand::ConfigureEdgePush { enabled });
    }

    pub fn update_display_layout(&self, displays: Vec<DisplayRect>) {
        self.send(HostInputCaptureCommand::UpdateDisplayLayout(displays));
    }

    pub fn enter_pch(&self, keyboard_forward: bool) {
        self.send(HostInputCaptureCommand::EnterPch { keyboard_forward });
    }

    pub fn set_keyboard_forward(&self, forward: bool) {
        self.send(HostInputCaptureCommand::SetKeyboardForward(forward));
    }

    pub fn exit_pch(&self, remote_initiated: bool, reason: HostCaptureDeactivateReason) {
        self.send(HostInputCaptureCommand::ExitPch {
            remote_initiated,
            reason,
        });
    }

    pub fn shutdown(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(HostInputCaptureCommand::Shutdown);
        }
        if let Some(wake) = &self.wake {
            wake.signal();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HostInputCapture {
    fn drop(&mut self) {
        self.shutdown();
    }
}
