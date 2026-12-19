//! Stage A isolated unit & integration tests:
//! - Cross-compositor real capability probing (Wayland globals, compositor virtual-output IPCs,
//!   read-only `/dev/uinput` access check, and zero-side-effect ambient read-only probe);
//! - In-memory Wayland virtual pointer (v2 output-bound) + virtual keyboard (memfd XKB keymap +
//!   modifiers) roundtrip and anti-stuck-key release over `UnixStream::pair()` (NEVER touches host `wayland-1`);
//! - In-memory `reis::eis` server <-> `EiInputClient` handshake, capability bind, input injection,
//!   and anti-stuck-key release over `UnixStream::pair()`;
//! - Multi-monitor coordinate mapping, modifier state machine, and `/dev/uinput` UAPI layout checks
//!   (NEVER opens real `/dev/uinput`);
//! - `DaemonCore` E2E routing of `MotionEvent`, `XRShellInputButtonEvent`, `InputDeviceEvent`,
//!   `desktop_remote_input` toggle gating + stuck-key release, and deduplicated `MouseCursorStyleEvent`;
//! - XCursor binary parsing, multi-format pixel normalization, geometric fallback classifier,
//!   bounded cache, read-only system theme validation, and Portal cursor-mode / PipeWire MetaCursor pod tests.

mod capabilities_probe;
mod common_helpers;
mod cursor_and_input_guards;
mod daemon_input_and_cursor;
mod portal_remote_desktop;
mod portal_strict_two_phase;
mod scroll_and_flood;
mod shell_and_multimonitor_fallback;
mod wayland_and_eis_core;
mod wayland_and_eis_multimonitor;
