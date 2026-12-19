//! Stage B regression suite: Scheme B pure Linux `evdev` on-demand host input capture +
//! official `S09` unified 3D cursor 90Hz desktop reflection lifecycle.
//!
//! ISOLATION GUARANTEE:
//! Every test in this file uses an injectable in-memory `EvdevSystem` / `EvdevDeviceHandle`
//! or `CustomHostCaptureBackend`. It NEVER opens or calls `EVIOCGRAB` on any real host
//! `/dev/input/event*` node, and passes 100% deterministically in sandboxes without `input`
//! group permissions.

mod daemon_handover_and_entries;
mod daemon_harness;
mod daemon_scroll_kbd_and_permissions;
mod evdev_device_and_hotplug;
mod evdev_fakes;
mod evdev_grab_and_escape;
mod hidpi_seams_and_hotplug_sync;
