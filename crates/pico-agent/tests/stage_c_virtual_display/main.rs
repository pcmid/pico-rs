//! Stage C isolated unit & in-memory integration tests for standard dynamic virtual extended displays:
//!
//! 1. In-process temporary Unix socket mocking Hyprland `.socket.sock`:
//!    - `AddVirtualDisplayRequest` -> `output create headless PICODisplay0` + `keyword monitor`
//!    - `SetDisplayResolutionRequest` -> `keyword monitor` resize + `UpdateDisplayLayoutEvent`
//!    - `CloseDisplayRequest` -> `output remove` + `UpdateDisplayEvent(add_flag=false)`
//!    - Disconnect / `Drop` auto-cleanup + creation/readiness failure rollback + command-injection rejection
//! 2. In-process temporary Unix socket mocking Sway `$SWAYSOCK` binary `i3-ipc`:
//!    - `GET_OUTPUTS` before/after diffing to identify newly created `HEADLESS-<N>` while protecting
//!      pre-existing `HEADLESS-1` and physical outputs
//!    - Resolution update, `unplug` removal, legacy `unplug` -> `disable` fallback, rollback & `Drop`
//! 3. Isolated private `dbus-daemon` mocking XDG Desktop Portal `ScreenCast` (`VIRTUAL` = `4`):
//!    - Verifies `AvailableSourceTypes & 4`, `CreateSession`, `SelectSources(types=4)`, `Start`,
//!      `OpenPipeWireRemote` FD duplication, fixed-size `SetDisplayResolutionRequest` sync, and
//!      `org.freedesktop.portal.Session.Close` on `CloseDisplayRequest` / disconnect / `Drop`
//! 4. Real Wayland `wl_output` readiness waiter + hot-added virtual `wl_output` input targeting
//!    in `WaylandVirtualInputBackend` (v2 per-output virtual pointer)
//! 5. Unsupported environment (niri 26.04 capability profile, `virtual_output_creation == false`):
//!    - `DaemonCore` honestly rejects `AddVirtualDisplayRequest` with error `RpcResult`, emits zero
//!      `UpdateDisplayEvent`, generates zero fake black frames, and leaves physical streaming intact.
//!
//! Host isolation guarantee: NEVER touches host `wayland-1`, `$NIRI_SOCKET`, real D-Bus session,
//! `/run/user/1000/pico-rs`, or `~/.config`.

mod async_and_unsupported;
mod cursor_and_shutdown_lifecycle;
mod harness;
mod hyprland_mock;
mod portal_virtual;
mod sway_mock;
mod wayland_output_and_input;
