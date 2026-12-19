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

mod edge_push;
mod engine;
mod engine_events;
mod evdev;
mod guards;
mod types;
mod worker;

const LOG_TARGET: &str = module_path!();

pub use edge_push::EdgePushDetector;
pub use engine::{CapturePhase, EvdevCaptureEngine};
pub use evdev::{
    EvdevDeviceHandle, EvdevDeviceInfo, EvdevGrabResult, EvdevHotplugEvent, EvdevInputId,
    EvdevSystem, RawEvdevEvent, classify_evdev_capabilities, is_self_virtual_device,
    probe_evdev_input_capture_available, probe_evdev_input_capture_with_system, set_evdev_bit,
    test_evdev_bit,
};
pub use guards::{ShortcutEscapeTracker, ShortcutKeyDecision};
pub use types::{
    CustomHostCaptureBackend, DEFAULT_EDGE_PUSH_THRESHOLD_PX, DEFAULT_EDGE_PUSH_WINDOW,
    DEFAULT_EDGE_REENTRY_COOLDOWN, DEFAULT_EDGE_TOLERANCE_PX, DisplayRect, EV_KEY, EV_REL, EV_SYN,
    EdgeEntryInfo, HostCaptureDeactivateReason, HostCursorPosition, HostInputCaptureCommand,
    HostInputCaptureEvent, HostInputCaptureTier, HostInputEventSink, LatestHostMotionSlot,
    OuterScreenEdge, REL_HWHEEL, REL_HWHEEL_HI_RES, REL_WHEEL, REL_WHEEL_HI_RES, REL_X, REL_Y,
    SYN_REPORT, SharedCursorPosition, SplitHostInputEventSink, is_droppable_host_capture_event,
    new_split_host_input_event_channels,
};
pub use worker::HostInputCapture;
