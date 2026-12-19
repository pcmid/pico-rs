use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pico_protocol::messages::{InputDeviceEvent, InputDeviceType, MOUSE_MOVE_KEYCODE};
use tokio::sync::mpsc as tokio_mpsc;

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

pub(super) const HI_RES_WHEEL_UNITS_PER_DETENT: f32 = 120.0;
pub(super) const EVDEV_KEY_BITS_BYTES: usize = 96; // covers codes 0..=767 (KEY_MAX = 0x2ff = 767)
pub(super) const EVDEV_REL_BITS_BYTES: usize = 4; // covers REL_MAX = 0x0f
pub(super) const EVDEV_EV_BITS_BYTES: usize = 4; // covers EV_MAX = 0x1f

// Exact ioctl request codes per Linux `<linux/input.h>` on x86_64 / aarch64.
pub(super) const EVIOCGID: libc::Ioctl = 0x8008_4502;
pub(super) const EVIOCGNAME_256: libc::Ioctl = 0x8100_4506;
pub(super) const EVIOCGKEY_96: libc::Ioctl = 0x8060_4518;
pub(super) const EVIOCGBIT_EV_4: libc::Ioctl = 0x8004_4520;
pub(super) const EVIOCGBIT_KEY_96: libc::Ioctl = 0x8060_4521;
pub(super) const EVIOCGBIT_REL_4: libc::Ioctl = 0x8004_4522;
pub(super) const EVIOCGRAB: libc::Ioctl = 0x4004_4590;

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
