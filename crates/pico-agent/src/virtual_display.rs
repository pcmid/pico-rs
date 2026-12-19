//! Cross-compositor unprivileged dynamic virtual extended display management.
//!
//! Strictly implements standard unprivileged compositor virtual-output interfaces only — zero
//! kernel/DRM hardware emulation, zero idle physical connector hijacking, zero nested headless
//! compositors, and zero fake black-frame virtual displays:
//!
//! - **XDG Desktop Portal `ScreenCast` (`SourceType = VIRTUAL = 4`)**: Creates an independent
//!   Portal session via `zbus`, receives the compositor-allocated PipeWire `node_id` and stream
//!   geometry, hands a duplicated CLOEXEC PipeWire FD to `XdgPortalPipeWireBackend` for DMA-BUF
//!   zero-copy capture, and closes the Portal session immediately on `CloseDisplay`, disconnect,
//!   or drop.
//! - **Hyprland native headless output IPC**: Communicates directly with `.socket.sock`
//!   (`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock`, fallback `/tmp/hypr/...`),
//!   allocating non-conflicting strictly alphanumeric names (`PICODisplay0`, ...), running
//!   `output create headless <name>` + `keyword monitor <name>,<w>x<h>@<hz>,auto,1`, waiting for
//!   Wayland `wl_output` readiness, and cleaning up via `output remove <name>` with rollback & Drop.
//! - **Sway native headless output IPC**: Communicates directly with `$SWAYSOCK` over binary
//!   `i3-ipc` framing, diffing `GET_OUTPUTS` before/after `create_output` to identify the exact
//!   newly created `HEADLESS-<N>`, configuring resolution via `output HEADLESS-<N> resolution ...`,
//!   waiting for Wayland `wl_output` readiness, and tearing down only session-owned outputs via
//!   `unplug` (falling back to `disable` on older Sway) with rollback & Drop.
//! - **Standard extension point (`VirtualOutputProvider`)**: Allows future compositors exposing a
//!   standard unprivileged virtual-output protocol or IPC to plug in cleanly without hardcoding.

mod hyprland;
mod manager;
mod portal;
mod portal_worker;
mod sway;
mod types;

const LOG_TARGET: &str = module_path!();

pub use hyprland::{HyprlandVirtualOutputProvider, resolve_hyprland_socket_from_env};
pub use manager::{ManagedVirtualDisplay, VirtualDisplayManager, is_safe_socket_path};
pub use portal::{PortalBusTarget, PortalVirtualOutputProvider};
pub use portal_worker::parse_portal_virtual_stream_geometry;
pub use sway::{SwayVirtualOutputProvider, resolve_sway_socket_from_env};
pub use types::{
    CreatedVirtualOutput, DEFAULT_VIRTUAL_DISPLAY_HEIGHT, DEFAULT_VIRTUAL_DISPLAY_WIDTH,
    MAX_ACTIVE_VIRTUAL_DISPLAYS, PORTAL_SOURCE_TYPE_VIRTUAL, ReadyWaylandOutput,
    RealWaylandOutputWaiter, VirtualDisplayBackendKind, VirtualDisplayCaptureHandle,
    VirtualDisplayError, VirtualOutputCreateRequest, VirtualOutputProvider,
    VirtualOutputResolution, WaylandOutputReadinessWaiter, validate_hyprland_output_name,
    validate_sway_headless_name, validate_virtual_geometry,
};
