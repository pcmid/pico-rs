use std::fmt;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::time::Duration;

use crate::capabilities::{resolve_wayland_socket_from_env, wait_for_wayland_output};

/// Default initial virtual display resolution aligned with PICO Connect Stage 1/2 wire protocol.
pub const DEFAULT_VIRTUAL_DISPLAY_WIDTH: u32 = 2560;
pub const DEFAULT_VIRTUAL_DISPLAY_HEIGHT: u32 = 1440;
/// Maximum simultaneous virtual extended displays per authorized headset session.
pub const MAX_ACTIVE_VIRTUAL_DISPLAYS: usize = 3;

/// XDG Desktop Portal `org.freedesktop.portal.ScreenCast` `VIRTUAL` source type bit (`1 << 2`).
pub const PORTAL_SOURCE_TYPE_VIRTUAL: u32 = 4;

pub(super) const DEFAULT_IPC_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const DEFAULT_WAYLAND_READY_TIMEOUT: Duration = Duration::from_secs(3);
pub(super) const DEFAULT_PORTAL_NON_INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const DEFAULT_PORTAL_START_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) const MAX_IPC_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

pub(super) const I3_IPC_MAGIC: &[u8; 6] = b"i3-ipc";
pub(super) const I3_IPC_RUN_COMMAND: u32 = 0;
pub(super) const I3_IPC_GET_OUTPUTS: u32 = 3;

/// Standardized backend kind for dynamic virtual display creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VirtualDisplayBackendKind {
    /// Standard XDG Desktop Portal `org.freedesktop.portal.ScreenCast` (`SourceType = VIRTUAL`).
    XdgPortalScreenCastVirtual,
    /// Unprivileged compositor headless output IPC (`HYPRLAND_INSTANCE_SIGNATURE`).
    HyprlandHeadlessIpc,
    /// Unprivileged compositor headless output IPC (`SWAYSOCK` i3-ipc binary socket).
    SwayHeadlessIpc,
}

impl VirtualDisplayBackendKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::XdgPortalScreenCastVirtual => "XDG ScreenCast Portal (Virtual)",
            Self::HyprlandHeadlessIpc => "Wayland Headless Output IPC (Hyprland)",
            Self::SwayHeadlessIpc => "Wayland Headless Output IPC (Sway)",
        }
    }
}

/// Request parameters for creating a standard dynamic virtual extended display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualOutputCreateRequest {
    /// Suggested logical display name (e.g. `"PICODisplay0"`).
    pub requested_name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub origin_x: i32,
    pub origin_y: i32,
}

/// Metadata returned by a `VirtualOutputProvider` after creating a real virtual output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedVirtualOutput {
    /// Backend-private handle identifier used for resize, capture handle lookup, and destruction.
    pub backend_handle_id: String,
    /// Actual compositor output / connector name (e.g. `"PICODisplay0"`, `"HEADLESS-1"`, or
    /// `"portal-virtual-node-<id>"`), used by Wayland capture and multi-monitor input targeting.
    pub output_name: String,
    /// Friendly display name exposed to the headset (e.g. `"PICODisplay0"`).
    pub display_name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    /// PipeWire video stream node ID when backed by XDG ScreenCast Portal `VIRTUAL`.
    pub pipewire_node_id: Option<u32>,
    /// Whether the backend supports runtime compositor-side output resizing.
    pub supports_resize: bool,
}

/// Applied geometry returned after `resize_output`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualOutputResolution {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub origin_x: i32,
    pub origin_y: i32,
}

/// Capture attachment target handed from `VirtualDisplayManager` to the zero-copy desktop encoder.
#[derive(Debug)]
pub enum VirtualDisplayCaptureHandle {
    /// Native compositor `wl_output` captured via `ExtImageCopyCaptureBackend` or
    /// `WlrScreencopyBackend` with strict output name matching.
    WaylandOutput { output_name: String },
    /// Live PipeWire video node created by XDG ScreenCast Portal (`VIRTUAL`), paired with a
    /// duplicated CLOEXEC PipeWire remote file descriptor.
    PipeWireNode { node_id: u32, pw_fd: OwnedFd },
}

/// Errors returned by standard virtual display backends and manager.
#[derive(Debug, thiserror::Error)]
pub enum VirtualDisplayError {
    #[error("standard virtual display creation is not supported in the current desktop session")]
    Unsupported,

    #[error("virtual display limit reached (max {0})")]
    LimitReached(usize),

    #[error("virtual display not found: {0}")]
    NotFound(String),

    #[error("invalid virtual display parameter: {0}")]
    InvalidParam(String),

    #[error("compositor virtual output IPC failed: {0}")]
    Ipc(String),

    #[error("XDG Desktop Portal ScreenCast VIRTUAL failed: {0}")]
    Portal(String),

    #[error("Wayland virtual output readiness failed: {0}")]
    WaylandReadiness(String),
}

/// Standard unprivileged extension point for dynamic virtual display providers.
///
/// Only standard compositor virtual-output interfaces (XDG Desktop Portal `ScreenCast` `VIRTUAL`,
/// native compositor headless output IPCs, or future standard Wayland virtual-output protocols)
/// may implement this trait.
pub trait VirtualOutputProvider: Send + Sync + fmt::Debug {
    fn backend_kind(&self) -> VirtualDisplayBackendKind;
    fn backend_name(&self) -> &'static str {
        self.backend_kind().label()
    }

    /// Create a new dynamic virtual output. Must roll back any partially created output on error.
    fn create_output(
        &self,
        req: &VirtualOutputCreateRequest,
    ) -> Result<CreatedVirtualOutput, VirtualDisplayError>;

    /// Resize a previously created virtual output owned by this provider.
    /// Fixed-size backends (e.g. XDG Portal `VIRTUAL`) honestly return their current real geometry.
    fn resize_output(
        &self,
        backend_handle_id: &str,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<VirtualOutputResolution, VirtualDisplayError>;

    /// Acquire a capture handle for zero-copy desktop capture of this virtual output.
    fn capture_handle(
        &self,
        backend_handle_id: &str,
    ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError>;

    /// Destroy a virtual output previously created by this provider.
    /// Must strictly refuse to touch any output not created by this provider instance.
    fn destroy_output(&self, backend_handle_id: &str) -> Result<(), VirtualDisplayError>;

    /// Best-effort destroy all remaining virtual outputs owned by this provider.
    fn destroy_all(&self);
}

// =============================================================================
// Input validation & shared helpers
// =============================================================================

/// Strictly validate a Hyprland headless output name: non-empty, <= 64 bytes, starting with an
/// ASCII letter and containing ASCII alphanumeric characters only (prevents command injection).
pub fn validate_hyprland_output_name(name: &str) -> Result<(), VirtualDisplayError> {
    if name.is_empty() || name.len() > 64 {
        return Err(VirtualDisplayError::InvalidParam(format!(
            "invalid virtual output name length: '{}'",
            name
        )));
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphabetic() || !bytes.iter().all(|b| b.is_ascii_alphanumeric()) {
        return Err(VirtualDisplayError::InvalidParam(format!(
            "virtual output name must be strictly ASCII alphanumeric starting with a letter: '{name}'"
        )));
    }
    Ok(())
}

/// Strictly validate a Sway dynamically generated headless output name (`HEADLESS-<N>`).
pub fn validate_sway_headless_name(name: &str) -> Result<(), VirtualDisplayError> {
    let Some(suffix) = name.strip_prefix("HEADLESS-") else {
        return Err(VirtualDisplayError::InvalidParam(format!(
            "expected HEADLESS-* output name from Sway, got '{name}'"
        )));
    };
    if suffix.is_empty()
        || suffix.len() > 32
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(VirtualDisplayError::InvalidParam(format!(
            "invalid HEADLESS output suffix in '{name}'"
        )));
    }
    Ok(())
}

/// Validate requested virtual display geometry and refresh rate.
pub fn validate_virtual_geometry(
    width: u32,
    height: u32,
    refresh_hz: u32,
) -> Result<(), VirtualDisplayError> {
    if !(64..=7680).contains(&width) || !(64..=4320).contains(&height) {
        return Err(VirtualDisplayError::InvalidParam(format!(
            "unsupported virtual display resolution {width}x{height}"
        )));
    }
    if !(1..=240).contains(&refresh_hz) {
        return Err(VirtualDisplayError::InvalidParam(format!(
            "unsupported virtual display refresh rate {refresh_hz}Hz"
        )));
    }
    Ok(())
}

pub(super) fn dup_fd_cloexec(fd: &OwnedFd) -> Result<OwnedFd, VirtualDisplayError> {
    // SAFETY: `fd` is a valid open file descriptor owned by the caller; `F_DUPFD_CLOEXEC` creates
    // an independent descriptor with `FD_CLOEXEC` set atomically.
    let dup = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(VirtualDisplayError::Portal(format!(
            "failed to duplicate PipeWire remote fd: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: `dup` was just returned as a valid non-negative FD by `fcntl`.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

// =============================================================================
// Wayland `wl_output` readiness waiter (shared by Hyprland & Sway backends)
// =============================================================================

/// Observed geometry of a newly advertised Wayland `wl_output`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyWaylandOutput {
    pub output_name: String,
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

/// Waits until a newly created native headless output is advertised as a ready `wl_output`.
pub trait WaylandOutputReadinessWaiter: Send + Sync + fmt::Debug {
    fn wait_for_output(
        &self,
        expected_name: &str,
        timeout: Duration,
    ) -> Result<ReadyWaylandOutput, VirtualDisplayError>;
}

/// Production Wayland `wl_output` readiness waiter backed by a single persistent Wayland
/// event connection (zero short-connection polling).
#[derive(Clone, Debug, Default)]
pub struct RealWaylandOutputWaiter {
    socket_path_override: Option<PathBuf>,
}

impl RealWaylandOutputWaiter {
    pub fn from_env() -> Self {
        Self {
            socket_path_override: None,
        }
    }

    pub fn for_socket(socket_path: PathBuf) -> Self {
        Self {
            socket_path_override: Some(socket_path),
        }
    }

    pub fn with_poll_interval(self, _interval: Duration) -> Self {
        self
    }
}

impl WaylandOutputReadinessWaiter for RealWaylandOutputWaiter {
    fn wait_for_output(
        &self,
        expected_name: &str,
        timeout: Duration,
    ) -> Result<ReadyWaylandOutput, VirtualDisplayError> {
        let socket_path = match &self.socket_path_override {
            Some(path) => path.clone(),
            None => resolve_wayland_socket_from_env().ok_or_else(|| {
                VirtualDisplayError::WaylandReadiness(
                    "WAYLAND_DISPLAY is not available for virtual output readiness check"
                        .to_owned(),
                )
            })?,
        };

        let (out, mode) = wait_for_wayland_output(&socket_path, expected_name, timeout)
            .map_err(VirtualDisplayError::WaylandReadiness)?;
        Ok(ReadyWaylandOutput {
            output_name: expected_name.to_owned(),
            origin_x: out.origin_x,
            origin_y: out.origin_y,
            width: mode.width,
            height: mode.height,
            refresh_hz: mode.refresh_hz.max(1),
        })
    }
}
