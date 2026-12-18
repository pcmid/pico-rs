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

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use pico_ipc::control::{HostCapabilities, VirtualDisplayDesc};
use pico_ipc::time::MonotonicNs;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Structure, Value};

use crate::capabilities::{
    probe_hyprland_virtual_output_ipc_socket, probe_sway_virtual_output_ipc_socket,
    resolve_wayland_socket_from_env, wait_for_wayland_output,
};
use crate::desktop_capture::{
    DesktopCaptureError, call_portal_request_with_presubscribe, portal_request_path_for_sender,
    select_portal_cursor_mode,
};

/// Default initial virtual display resolution aligned with PICO Connect Stage 1/2 wire protocol.
pub const DEFAULT_VIRTUAL_DISPLAY_WIDTH: u32 = 2560;
pub const DEFAULT_VIRTUAL_DISPLAY_HEIGHT: u32 = 1440;
/// Maximum simultaneous virtual extended displays per authorized headset session.
pub const MAX_ACTIVE_VIRTUAL_DISPLAYS: usize = 3;

/// XDG Desktop Portal `org.freedesktop.portal.ScreenCast` `VIRTUAL` source type bit (`1 << 2`).
pub const PORTAL_SOURCE_TYPE_VIRTUAL: u32 = 4;

const DEFAULT_IPC_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_WAYLAND_READY_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_PORTAL_NON_INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_PORTAL_START_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_IPC_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

const I3_IPC_MAGIC: &[u8; 6] = b"i3-ipc";
const I3_IPC_RUN_COMMAND: u32 = 0;
const I3_IPC_GET_OUTPUTS: u32 = 3;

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

fn dup_fd_cloexec(fd: &OwnedFd) -> Result<OwnedFd, VirtualDisplayError> {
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

// =============================================================================
// Backend 1: XDG Desktop Portal `ScreenCast` (`SourceType = VIRTUAL = 4`)
// =============================================================================

/// Connection target for `PortalVirtualOutputProvider`.
#[derive(Clone, Debug)]
pub enum PortalBusTarget {
    /// Production: connect to the user's ambient D-Bus session bus (`org.freedesktop.portal.Desktop`).
    SessionBus,
    /// Isolated test target: connect to a dedicated D-Bus address (e.g. private `dbus-daemon`).
    CustomAddress(String),
}

struct PortalVirtualSessionEntry {
    session_handle: OwnedObjectPath,
    node_id: u32,
    pw_fd: OwnedFd,
    width: u32,
    height: u32,
    refresh_hz: u32,
    origin_x: i32,
    origin_y: i32,
}

impl fmt::Debug for PortalVirtualSessionEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortalVirtualSessionEntry")
            .field("session_handle", &self.session_handle.as_str())
            .field("node_id", &self.node_id)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("refresh_hz", &self.refresh_hz)
            .field("origin_x", &self.origin_x)
            .field("origin_y", &self.origin_y)
            .finish()
    }
}

struct PortalWorkerHandle {
    cmd_tx: tokio::sync::mpsc::UnboundedSender<PortalWorkerCmd>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for PortalWorkerHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(PortalWorkerCmd::Shutdown);
        if let Some(t) = self.thread.take() {
            run_blocking_friendly(move || {
                let _ = t.join();
            });
        }
    }
}

enum PortalWorkerCmd {
    Create {
        fallback_w: u32,
        fallback_h: u32,
        fallback_x: i32,
        fallback_y: i32,
        refresh_hz: u32,
        reply: std::sync::mpsc::SyncSender<Result<PortalVirtualSessionEntry, VirtualDisplayError>>,
    },
    Close {
        session_handle: OwnedObjectPath,
        reply: std::sync::mpsc::SyncSender<()>,
    },
    Shutdown,
}

/// Standard XDG Desktop Portal `ScreenCast` `VIRTUAL (SourceType = 4)` virtual display provider.
///
/// Keeps a persistent D-Bus session connection on a dedicated worker thread so every created
/// Portal `Session` remains owned by the same unique bus name for its full lifetime and is closed
/// synchronously via `org.freedesktop.portal.Session.Close` from that same sender on teardown.
pub struct PortalVirtualOutputProvider {
    bus_target: PortalBusTarget,
    paint_cursors: bool,
    has_cursor_observer: bool,
    non_interactive_timeout: Duration,
    start_timeout: Duration,
    caller_wait_timeout: Option<Duration>,
    worker: Mutex<Option<PortalWorkerHandle>>,
    sessions: Mutex<HashMap<String, PortalVirtualSessionEntry>>,
}

impl fmt::Debug for PortalVirtualOutputProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.sessions.lock().map(|m| m.len()).unwrap_or(0);
        f.debug_struct("PortalVirtualOutputProvider")
            .field("bus_target", &self.bus_target)
            .field("paint_cursors", &self.paint_cursors)
            .field("active_sessions", &count)
            .finish()
    }
}

impl PortalVirtualOutputProvider {
    pub fn new_session_bus(paint_cursors: bool, has_cursor_observer: bool) -> Self {
        Self {
            bus_target: PortalBusTarget::SessionBus,
            paint_cursors,
            has_cursor_observer,
            non_interactive_timeout: DEFAULT_PORTAL_NON_INTERACTIVE_TIMEOUT,
            start_timeout: DEFAULT_PORTAL_START_TIMEOUT,
            caller_wait_timeout: None,
            worker: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn new_for_bus_address(
        bus_address: impl Into<String>,
        paint_cursors: bool,
        has_cursor_observer: bool,
    ) -> Self {
        Self {
            bus_target: PortalBusTarget::CustomAddress(bus_address.into()),
            paint_cursors,
            has_cursor_observer,
            non_interactive_timeout: Duration::from_secs(5),
            start_timeout: Duration::from_secs(5),
            caller_wait_timeout: None,
            worker: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_timeouts(mut self, non_interactive: Duration, start: Duration) -> Self {
        self.non_interactive_timeout = non_interactive;
        self.start_timeout = start;
        self
    }

    pub fn with_caller_wait_timeout(mut self, timeout: Duration) -> Self {
        self.caller_wait_timeout = Some(timeout);
        self
    }

    fn ensure_worker(
        &self,
    ) -> Result<tokio::sync::mpsc::UnboundedSender<PortalWorkerCmd>, VirtualDisplayError> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| VirtualDisplayError::Portal("Portal worker lock poisoned".to_owned()))?;
        if let Some(handle) = guard.as_ref() {
            return Ok(handle.cmd_tx.clone());
        }

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<PortalWorkerCmd>();
        let bus_target = self.bus_target.clone();
        let paint_cursors = self.paint_cursors;
        let has_cursor_observer = self.has_cursor_observer;
        let non_interactive_timeout = self.non_interactive_timeout;
        let start_timeout = self.start_timeout;

        let thread = thread::Builder::new()
            .name("pico-portal-vdisp".to_owned())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(run_portal_worker_loop(
                    cmd_rx,
                    bus_target,
                    paint_cursors,
                    has_cursor_observer,
                    non_interactive_timeout,
                    start_timeout,
                ));
            })
            .map_err(|e| {
                VirtualDisplayError::Portal(format!("failed to spawn Portal worker thread: {e}"))
            })?;

        *guard = Some(PortalWorkerHandle {
            cmd_tx: cmd_tx.clone(),
            thread: Some(thread),
        });
        Ok(cmd_tx)
    }

    fn close_portal_session_sync(&self, session_handle: OwnedObjectPath) {
        let cmd_tx = match self.worker.lock() {
            Ok(guard) => guard.as_ref().map(|h| h.cmd_tx.clone()),
            Err(_) => None,
        };
        let Some(cmd_tx) = cmd_tx else {
            return;
        };
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel::<()>(1);
        if cmd_tx
            .send(PortalWorkerCmd::Close {
                session_handle,
                reply: reply_tx,
            })
            .is_ok()
        {
            let _ = recv_timeout_unblocking(&reply_rx, Duration::from_secs(3));
        }
    }
}

fn run_blocking_friendly<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

fn recv_timeout_unblocking<T>(
    rx: &std::sync::mpsc::Receiver<T>,
    timeout: Duration,
) -> Result<T, std::sync::mpsc::RecvTimeoutError> {
    run_blocking_friendly(|| rx.recv_timeout(timeout))
}

impl Drop for PortalVirtualOutputProvider {
    fn drop(&mut self) {
        self.destroy_all();
        if let Ok(mut guard) = self.worker.lock() {
            guard.take();
        }
    }
}

impl VirtualOutputProvider for PortalVirtualOutputProvider {
    fn backend_kind(&self) -> VirtualDisplayBackendKind {
        VirtualDisplayBackendKind::XdgPortalScreenCastVirtual
    }

    fn create_output(
        &self,
        req: &VirtualOutputCreateRequest,
    ) -> Result<CreatedVirtualOutput, VirtualDisplayError> {
        validate_virtual_geometry(req.width, req.height, req.refresh_hz)?;

        let cmd_tx = self.ensure_worker()?;
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        cmd_tx
            .send(PortalWorkerCmd::Create {
                fallback_w: req.width,
                fallback_h: req.height,
                fallback_x: req.origin_x,
                fallback_y: req.origin_y,
                refresh_hz: req.refresh_hz,
                reply: reply_tx,
            })
            .map_err(|_| {
                VirtualDisplayError::Portal("Portal virtual display worker terminated".to_owned())
            })?;

        let wait_limit = self.caller_wait_timeout.unwrap_or_else(|| {
            self.start_timeout + self.non_interactive_timeout + Duration::from_secs(5)
        });
        let entry = recv_timeout_unblocking(&reply_rx, wait_limit).map_err(|_| {
            VirtualDisplayError::Portal(
                "timed out waiting for Portal virtual display worker".to_owned(),
            )
        })??;

        let handle_id = entry.session_handle.as_str().to_owned();
        let output_name = format!("portal-virtual-node-{}", entry.node_id);
        let created = CreatedVirtualOutput {
            backend_handle_id: handle_id.clone(),
            output_name,
            display_name: req.requested_name.clone(),
            width: entry.width,
            height: entry.height,
            refresh_hz: entry.refresh_hz,
            origin_x: entry.origin_x,
            origin_y: entry.origin_y,
            pipewire_node_id: Some(entry.node_id),
            supports_resize: false,
        };

        let mut guard = self.sessions.lock().map_err(|_| {
            VirtualDisplayError::Portal("Portal virtual display session lock poisoned".to_owned())
        })?;
        guard.insert(handle_id, entry);
        tracing::info!(
            node_id = created.pipewire_node_id.unwrap_or(0),
            width = created.width,
            height = created.height,
            origin_x = created.origin_x,
            origin_y = created.origin_y,
            "created XDG ScreenCast Portal VIRTUAL display"
        );
        Ok(created)
    }

    fn resize_output(
        &self,
        backend_handle_id: &str,
        _width: u32,
        _height: u32,
        _refresh_hz: u32,
    ) -> Result<VirtualOutputResolution, VirtualDisplayError> {
        let guard = self.sessions.lock().map_err(|_| {
            VirtualDisplayError::Portal("Portal virtual display session lock poisoned".to_owned())
        })?;
        let entry = guard
            .get(backend_handle_id)
            .ok_or_else(|| VirtualDisplayError::NotFound(backend_handle_id.to_owned()))?;
        // XDG ScreenCast Portal v4/v5 sessions have compositor-fixed stream geometry; honestly
        // report the real active Portal stream dimensions for protocol synchronization.
        tracing::debug!(
            session = backend_handle_id,
            real_width = entry.width,
            real_height = entry.height,
            "Portal VIRTUAL session has fixed stream dimensions; syncing actual size"
        );
        Ok(VirtualOutputResolution {
            width: entry.width,
            height: entry.height,
            refresh_hz: entry.refresh_hz,
            origin_x: entry.origin_x,
            origin_y: entry.origin_y,
        })
    }

    fn capture_handle(
        &self,
        backend_handle_id: &str,
    ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError> {
        let guard = self.sessions.lock().map_err(|_| {
            VirtualDisplayError::Portal("Portal virtual display session lock poisoned".to_owned())
        })?;
        let entry = guard
            .get(backend_handle_id)
            .ok_or_else(|| VirtualDisplayError::NotFound(backend_handle_id.to_owned()))?;
        let pw_fd = dup_fd_cloexec(&entry.pw_fd)?;
        Ok(VirtualDisplayCaptureHandle::PipeWireNode {
            node_id: entry.node_id,
            pw_fd,
        })
    }

    fn destroy_output(&self, backend_handle_id: &str) -> Result<(), VirtualDisplayError> {
        let removed = {
            let mut guard = self.sessions.lock().map_err(|_| {
                VirtualDisplayError::Portal(
                    "Portal virtual display session lock poisoned".to_owned(),
                )
            })?;
            guard.remove(backend_handle_id)
        };
        let Some(entry) = removed else {
            return Err(VirtualDisplayError::NotFound(backend_handle_id.to_owned()));
        };
        let PortalVirtualSessionEntry {
            session_handle,
            node_id,
            pw_fd,
            ..
        } = entry;
        drop(pw_fd);
        self.close_portal_session_sync(session_handle);
        tracing::info!(
            node_id,
            session = backend_handle_id,
            "closed XDG ScreenCast Portal VIRTUAL display session"
        );
        Ok(())
    }

    fn destroy_all(&self) {
        let drained: Vec<(String, PortalVirtualSessionEntry)> = match self.sessions.lock() {
            Ok(mut guard) => guard.drain().collect(),
            Err(_) => return,
        };
        for (handle_id, entry) in drained {
            let PortalVirtualSessionEntry {
                session_handle,
                node_id,
                pw_fd,
                ..
            } = entry;
            drop(pw_fd);
            self.close_portal_session_sync(session_handle);
            tracing::debug!(
                node_id,
                session = %handle_id,
                "cleaned up XDG ScreenCast Portal VIRTUAL display on teardown"
            );
        }
    }
}

async fn run_portal_worker_loop(
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<PortalWorkerCmd>,
    bus_target: PortalBusTarget,
    paint_cursors: bool,
    has_cursor_observer: bool,
    non_interactive_timeout: Duration,
    start_timeout: Duration,
) {
    let mut cached_conn: Option<zbus::Connection> = None;

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            PortalWorkerCmd::Create {
                fallback_w,
                fallback_h,
                fallback_x,
                fallback_y,
                refresh_hz,
                reply,
            } => {
                let conn_res = match cached_conn.clone() {
                    Some(c) => Ok(c),
                    None => match connect_portal_bus(&bus_target, non_interactive_timeout).await {
                        Ok(c) => {
                            cached_conn = Some(c.clone());
                            Ok(c)
                        }
                        Err(e) => Err(e),
                    },
                };
                let active_conn = conn_res.as_ref().ok().cloned();
                let res = match conn_res {
                    Ok(conn) => {
                        let created = open_portal_virtual_screencast_on_conn(
                            &conn,
                            paint_cursors,
                            has_cursor_observer,
                            non_interactive_timeout,
                            start_timeout,
                            fallback_w,
                            fallback_h,
                            fallback_x,
                            fallback_y,
                            refresh_hz,
                        )
                        .await;
                        if let Err(VirtualDisplayError::Portal(_)) = &created {
                            // Clear cached D-Bus connection so transport/bus restarts recover
                            // cleanly on the next request instead of pinning a dead socket.
                            cached_conn = None;
                        }
                        created
                    }
                    Err(e) => {
                        cached_conn = None;
                        Err(e)
                    }
                };
                if let Err(unsent) = reply.send(res)
                    && let Ok(entry) = unsent.0
                {
                    let PortalVirtualSessionEntry {
                        session_handle,
                        node_id,
                        pw_fd,
                        ..
                    } = entry;
                    drop(pw_fd);
                    if let Some(conn) = active_conn.as_ref() {
                        if !close_portal_session_on_conn(conn, &session_handle).await {
                            cached_conn = None;
                        }
                    } else if let Ok(conn) =
                        connect_portal_bus(&bus_target, non_interactive_timeout).await
                    {
                        let _ = close_portal_session_on_conn(&conn, &session_handle).await;
                    }
                    tracing::warn!(
                        node_id,
                        session = %session_handle,
                        "caller timed out before receiving Portal virtual display; closed orphaned Portal session"
                    );
                }
            }
            PortalWorkerCmd::Close {
                session_handle,
                reply,
            } => {
                if cached_conn.is_none()
                    && let Ok(c) = connect_portal_bus(&bus_target, non_interactive_timeout).await
                {
                    cached_conn = Some(c);
                }
                if let Some(conn) = cached_conn.as_ref()
                    && !close_portal_session_on_conn(conn, &session_handle).await
                {
                    cached_conn = None;
                }
                let _ = reply.send(());
            }
            PortalWorkerCmd::Shutdown => break,
        }
    }
}

async fn connect_portal_bus(
    bus_target: &PortalBusTarget,
    method_timeout: Duration,
) -> Result<zbus::Connection, VirtualDisplayError> {
    let builder = match bus_target {
        PortalBusTarget::SessionBus => zbus::connection::Builder::session()
            .map_err(|e| VirtualDisplayError::Portal(format!("session bus builder failed: {e}")))?,
        PortalBusTarget::CustomAddress(addr) => zbus::connection::Builder::address(addr.as_str())
            .map_err(|e| {
            VirtualDisplayError::Portal(format!("custom bus address invalid: {e}"))
        })?,
    };
    builder
        .method_timeout(method_timeout)
        .build()
        .await
        .map_err(|e| VirtualDisplayError::Portal(format!("failed to connect to D-Bus: {e}")))
}

async fn close_portal_session_on_conn(
    conn: &zbus::Connection,
    session_handle: &OwnedObjectPath,
) -> bool {
    let builder = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .cache_properties(zbus::proxy::CacheProperties::No);
    if let Ok(builder) = builder.destination("org.freedesktop.portal.Desktop")
        && let Ok(builder) = builder.path(session_handle.as_str())
        && let Ok(builder) = builder.interface("org.freedesktop.portal.Session")
        && let Ok(proxy) = builder.build().await
    {
        return proxy.call::<_, _, ()>("Close", &()).await.is_ok();
    }
    false
}

fn make_portal_token(prefix: &str) -> String {
    let nanos = MonotonicNs::now().as_ns();
    format!("{prefix}_{}_{}", std::process::id(), nanos)
}

fn parse_i32_pair_from_owned_value(val: &OwnedValue) -> Option<(i32, i32)> {
    if let Ok((a, b)) = <(i32, i32)>::try_from(val.try_clone().ok()?) {
        return Some((a, b));
    }
    if let Ok((a, b)) = <(u32, u32)>::try_from(val.try_clone().ok()?) {
        return Some((i32::try_from(a).ok()?, i32::try_from(b).ok()?));
    }
    if let Ok(s) = val.downcast_ref::<Structure<'_>>() {
        let fields = s.fields();
        if fields.len() == 2 {
            let a = i32::try_from(&fields[0]).ok().or_else(|| {
                u32::try_from(&fields[0])
                    .ok()
                    .and_then(|v| i32::try_from(v).ok())
            })?;
            let b = i32::try_from(&fields[1]).ok().or_else(|| {
                u32::try_from(&fields[1])
                    .ok()
                    .and_then(|v| i32::try_from(v).ok())
            })?;
            return Some((a, b));
        }
    }
    None
}

/// Extract `(width, height, origin_x, origin_y)` from XDG ScreenCast `Start` stream properties.
pub fn parse_portal_virtual_stream_geometry(
    props: &HashMap<String, OwnedValue>,
    fallback_w: u32,
    fallback_h: u32,
    fallback_x: i32,
    fallback_y: i32,
) -> (u32, u32, i32, i32) {
    let (w, h) = props
        .get("size")
        .and_then(parse_i32_pair_from_owned_value)
        .filter(|&(w, h)| w > 0 && h > 0)
        .map_or((fallback_w, fallback_h), |(w, h)| (w as u32, h as u32));
    let (ox, oy) = props
        .get("position")
        .and_then(parse_i32_pair_from_owned_value)
        .unwrap_or((fallback_x, fallback_y));
    (w, h, ox, oy)
}

#[allow(clippy::too_many_arguments)]
async fn open_portal_virtual_screencast_on_conn(
    conn: &zbus::Connection,
    paint_cursors: bool,
    has_cursor_observer: bool,
    non_interactive_timeout: Duration,
    start_timeout: Duration,
    fallback_w: u32,
    fallback_h: u32,
    fallback_x: i32,
    fallback_y: i32,
    refresh_hz: u32,
) -> Result<PortalVirtualSessionEntry, VirtualDisplayError> {
    let sc = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination("org.freedesktop.portal.Desktop")
        .map_err(|e| VirtualDisplayError::Portal(e.to_string()))?
        .path("/org/freedesktop/portal/desktop")
        .map_err(|e| VirtualDisplayError::Portal(e.to_string()))?
        .interface("org.freedesktop.portal.ScreenCast")
        .map_err(|e| VirtualDisplayError::Portal(e.to_string()))?
        .build()
        .await
        .map_err(|e| {
            VirtualDisplayError::Portal(format!("failed to create ScreenCast proxy: {e}"))
        })?;

    let available_source_types = sc
        .get_property::<u32>("AvailableSourceTypes")
        .await
        .map_err(|e| {
            VirtualDisplayError::Portal(format!("failed to query AvailableSourceTypes: {e}"))
        })?;
    if (available_source_types & PORTAL_SOURCE_TYPE_VIRTUAL) == 0 {
        return Err(VirtualDisplayError::Unsupported);
    }

    let unique = conn
        .unique_name()
        .ok_or_else(|| {
            VirtualDisplayError::Portal("D-Bus connection has no unique name".to_owned())
        })?
        .as_str()
        .to_owned();

    // 1) CreateSession
    let create_req_tok = make_portal_token("pico_vd_create");
    let session_tok = make_portal_token("pico_vd_sess");
    let create_req_path = portal_request_path_for_sender(&unique, &create_req_tok);
    let create_res = call_portal_request_with_presubscribe(
        conn,
        Some("org.freedesktop.portal.Desktop"),
        &create_req_path,
        non_interactive_timeout,
        || async {
            let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
            opts.insert("handle_token", Value::from(create_req_tok.as_str()));
            opts.insert("session_handle_token", Value::from(session_tok.as_str()));
            sc.call("CreateSession", &(opts,))
                .await
                .map_err(|e| DesktopCaptureError::Portal(format!("CreateSession failed: {e}")))
        },
    )
    .await
    .map_err(|e| VirtualDisplayError::Portal(e.to_string()))?;

    let session_str: String = create_res
        .get("session_handle")
        .and_then(|v| v.downcast_ref::<String>().ok())
        .ok_or_else(|| {
            VirtualDisplayError::Portal("CreateSession returned no session_handle".to_owned())
        })?;
    let session_handle = OwnedObjectPath::try_from(session_str)
        .map_err(|e| VirtualDisplayError::Portal(format!("invalid session_handle: {e}")))?;

    let available_cursor_modes = sc
        .get_property::<u32>("AvailableCursorModes")
        .await
        .unwrap_or(2u32);
    let selected_cursor_mode =
        select_portal_cursor_mode(available_cursor_modes, paint_cursors, has_cursor_observer);

    // Steps 2..4 run with rollback on any error so we never leak an open Portal session.
    let setup_result: Result<PortalVirtualSessionEntry, VirtualDisplayError> = async {
        // 2) SelectSources with types = 4 (VIRTUAL)
        let sel_req_tok = make_portal_token("pico_vd_sel");
        let sel_req_path = portal_request_path_for_sender(&unique, &sel_req_tok);
        let _ = call_portal_request_with_presubscribe(
            conn,
            Some("org.freedesktop.portal.Desktop"),
            &sel_req_path,
            non_interactive_timeout,
            || async {
                let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
                opts.insert("handle_token", Value::from(sel_req_tok.as_str()));
                opts.insert("types", Value::from(PORTAL_SOURCE_TYPE_VIRTUAL));
                opts.insert("multiple", Value::from(false));
                opts.insert("cursor_mode", Value::from(selected_cursor_mode));
                opts.insert("persist_mode", Value::from(0u32));
                sc.call("SelectSources", &(&session_handle, opts))
                    .await
                    .map_err(|e| DesktopCaptureError::Portal(format!("SelectSources failed: {e}")))
            },
        )
        .await
        .map_err(|e| VirtualDisplayError::Portal(e.to_string()))?;

        // 3) Start -> compositor allocates dynamic virtual output + PipeWire node_id
        let start_req_tok = make_portal_token("pico_vd_start");
        let start_req_path = portal_request_path_for_sender(&unique, &start_req_tok);
        let start_res = call_portal_request_with_presubscribe(
            conn,
            Some("org.freedesktop.portal.Desktop"),
            &start_req_path,
            start_timeout,
            || async {
                let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
                opts.insert("handle_token", Value::from(start_req_tok.as_str()));
                sc.call("Start", &(&session_handle, "", opts))
                    .await
                    .map_err(|e| DesktopCaptureError::Portal(format!("Start failed: {e}")))
            },
        )
        .await
        .map_err(|e| VirtualDisplayError::Portal(e.to_string()))?;

        let streams: Vec<(u32, HashMap<String, OwnedValue>)> = start_res
            .get("streams")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(v).ok())
            .ok_or_else(|| {
                VirtualDisplayError::Portal(
                    "Portal Start returned no valid streams list".to_owned(),
                )
            })?;
        let (node_id, stream_props) = streams.first().ok_or_else(|| {
            VirtualDisplayError::Portal("Portal Start returned empty streams list".to_owned())
        })?;
        let (width, height, origin_x, origin_y) = parse_portal_virtual_stream_geometry(
            stream_props,
            fallback_w,
            fallback_h,
            fallback_x,
            fallback_y,
        );

        // 4) OpenPipeWireRemote -> acquire FD for zero-copy XdgPortalPipeWireBackend
        let open_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let zfd: zbus::zvariant::OwnedFd = sc
            .call("OpenPipeWireRemote", &(&session_handle, open_opts))
            .await
            .map_err(|e| VirtualDisplayError::Portal(format!("OpenPipeWireRemote failed: {e}")))?;
        let pw_fd: OwnedFd = zfd.into();

        Ok(PortalVirtualSessionEntry {
            session_handle: session_handle.clone(),
            node_id: *node_id,
            pw_fd,
            width,
            height,
            refresh_hz,
            origin_x,
            origin_y,
        })
    }
    .await;

    if setup_result.is_err() {
        let _ = close_portal_session_on_conn(conn, &session_handle).await;
    }
    setup_result
}

// =============================================================================
// Backend 2: Hyprland native unprivileged headless virtual output IPC
// =============================================================================

/// Resolve a live Hyprland `.socket.sock` path from `$HYPRLAND_INSTANCE_SIGNATURE` and
/// `$XDG_RUNTIME_DIR` (falling back to `/tmp/hypr`). Rejects path traversal in the signature.
pub fn resolve_hyprland_socket_from_env() -> Option<PathBuf> {
    let sig_os = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let sig = sig_os.to_str()?;
    if sig.is_empty()
        || sig.contains('/')
        || sig.contains('\\')
        || sig.contains("..")
        || sig.contains('\0')
    {
        return None;
    }
    let mut candidates = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        candidates.push(
            PathBuf::from(xdg)
                .join("hypr")
                .join(sig)
                .join(".socket.sock"),
        );
    }
    candidates.push(PathBuf::from("/tmp/hypr").join(sig).join(".socket.sock"));
    candidates
        .into_iter()
        .find(|p| p.exists() && probe_hyprland_virtual_output_ipc_socket(p))
}

#[derive(Clone, Debug)]
struct HyprlandMonitorEntry {
    name: String,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
}

#[derive(Clone, Debug)]
struct OwnedHeadlessOutput {
    output_name: String,
    width: u32,
    height: u32,
    refresh_hz: u32,
    origin_x: i32,
    origin_y: i32,
}

/// Unprivileged Hyprland headless virtual output IPC provider (`.socket.sock`).
pub struct HyprlandVirtualOutputProvider {
    socket_path: PathBuf,
    ipc_timeout: Duration,
    readiness_timeout: Duration,
    wayland_waiter: Arc<dyn WaylandOutputReadinessWaiter>,
    owned_outputs: Mutex<BTreeMap<String, OwnedHeadlessOutput>>,
}

impl fmt::Debug for HyprlandVirtualOutputProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let owned_count = self.owned_outputs.lock().map(|m| m.len()).unwrap_or(0);
        f.debug_struct("HyprlandVirtualOutputProvider")
            .field("socket_path", &self.socket_path)
            .field("owned_outputs", &owned_count)
            .finish()
    }
}

impl HyprlandVirtualOutputProvider {
    pub fn detect_from_env() -> Option<Self> {
        let socket_path = resolve_hyprland_socket_from_env()?;
        Some(Self::with_socket(
            socket_path,
            Arc::new(RealWaylandOutputWaiter::from_env()),
        ))
    }

    pub fn with_socket(
        socket_path: PathBuf,
        wayland_waiter: Arc<dyn WaylandOutputReadinessWaiter>,
    ) -> Self {
        Self {
            socket_path,
            ipc_timeout: DEFAULT_IPC_TIMEOUT,
            readiness_timeout: DEFAULT_WAYLAND_READY_TIMEOUT,
            wayland_waiter,
            owned_outputs: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn with_readiness_timeout(mut self, timeout: Duration) -> Self {
        self.readiness_timeout = timeout;
        self
    }

    fn send_command(&self, cmd: &str) -> Result<String, VirtualDisplayError> {
        let mut stream = UnixStream::connect(&self.socket_path).map_err(|e| {
            VirtualDisplayError::Ipc(format!(
                "failed to connect to Hyprland IPC socket '{}': {e}",
                self.socket_path.display()
            ))
        })?;
        let _ = stream.set_read_timeout(Some(self.ipc_timeout));
        let _ = stream.set_write_timeout(Some(self.ipc_timeout));
        stream.write_all(cmd.as_bytes()).map_err(|e| {
            VirtualDisplayError::Ipc(format!("failed to write Hyprland IPC command: {e}"))
        })?;
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut raw = Vec::new();
        stream
            .take(MAX_IPC_RESPONSE_BYTES as u64)
            .read_to_end(&mut raw)
            .map_err(|e| {
                VirtualDisplayError::Ipc(format!("failed to read Hyprland IPC response: {e}"))
            })?;
        Ok(String::from_utf8_lossy(&raw).into_owned())
    }

    fn send_ok_command(&self, cmd: &str) -> Result<(), VirtualDisplayError> {
        let reply = self.send_command(cmd)?;
        let trimmed = reply.trim();
        if trimmed.eq_ignore_ascii_case("ok") {
            Ok(())
        } else {
            Err(VirtualDisplayError::Ipc(format!(
                "Hyprland IPC command '{cmd}' failed: {trimmed}"
            )))
        }
    }

    fn query_monitors(&self) -> Result<Vec<HyprlandMonitorEntry>, VirtualDisplayError> {
        let raw = self.send_command("j/monitors")?;
        let val: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
            VirtualDisplayError::Ipc(format!("invalid JSON from Hyprland j/monitors: {e}"))
        })?;
        let arr = val.as_array().ok_or_else(|| {
            VirtualDisplayError::Ipc("Hyprland j/monitors did not return an array".to_owned())
        })?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let origin_x = item.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let origin_y = item.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let width = item.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let height = item.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            out.push(HyprlandMonitorEntry {
                name: name.to_owned(),
                origin_x,
                origin_y,
                width,
                height,
            });
        }
        Ok(out)
    }

    fn allocate_non_conflicting_name(
        requested: &str,
        existing_monitors: &[HyprlandMonitorEntry],
        owned: &BTreeMap<String, OwnedHeadlessOutput>,
    ) -> Result<String, VirtualDisplayError> {
        let existing_names: BTreeSet<&str> = existing_monitors
            .iter()
            .map(|m| m.name.as_str())
            .chain(owned.keys().map(String::as_str))
            .collect();

        if validate_hyprland_output_name(requested).is_ok() && !existing_names.contains(requested) {
            return Ok(requested.to_owned());
        }

        for idx in 0..64u32 {
            let candidate = format!("PICODisplay{idx}");
            if !existing_names.contains(candidate.as_str()) {
                return Ok(candidate);
            }
        }
        Err(VirtualDisplayError::LimitReached(
            MAX_ACTIVE_VIRTUAL_DISPLAYS,
        ))
    }

    fn rollback_remove(&self, name: &str) {
        if validate_hyprland_output_name(name).is_err() {
            return;
        }
        let cmd = format!("output remove {name}");
        if let Err(err) = self.send_ok_command(&cmd) {
            tracing::warn!(output = name, %err, "rollback Hyprland headless output removal failed");
        }
    }
}

impl Drop for HyprlandVirtualOutputProvider {
    fn drop(&mut self) {
        self.destroy_all();
    }
}

impl VirtualOutputProvider for HyprlandVirtualOutputProvider {
    fn backend_kind(&self) -> VirtualDisplayBackendKind {
        VirtualDisplayBackendKind::HyprlandHeadlessIpc
    }

    fn create_output(
        &self,
        req: &VirtualOutputCreateRequest,
    ) -> Result<CreatedVirtualOutput, VirtualDisplayError> {
        validate_virtual_geometry(req.width, req.height, req.refresh_hz)?;

        let mut guard = self.owned_outputs.lock().map_err(|_| {
            VirtualDisplayError::Ipc("Hyprland virtual output lock poisoned".to_owned())
        })?;

        let existing = self.query_monitors()?;
        let output_name =
            Self::allocate_non_conflicting_name(&req.requested_name, &existing, &guard)?;
        validate_hyprland_output_name(&output_name)?;

        let create_cmd = format!("output create headless {output_name}");
        self.send_ok_command(&create_cmd)?;

        let mode_cmd = format!(
            "keyword monitor {output_name},{}x{}@{},auto,1",
            req.width, req.height, req.refresh_hz
        );
        if let Err(err) = self.send_ok_command(&mode_cmd) {
            self.rollback_remove(&output_name);
            return Err(err);
        }

        let wl_ready = match self
            .wayland_waiter
            .wait_for_output(&output_name, self.readiness_timeout)
        {
            Ok(ready) => ready,
            Err(err) => {
                tracing::warn!(
                    output = %output_name,
                    %err,
                    "Hyprland headless output did not become ready on Wayland; rolling back"
                );
                self.rollback_remove(&output_name);
                return Err(err);
            }
        };

        let (origin_x, origin_y, width, height) = self
            .query_monitors()
            .ok()
            .and_then(|list| list.into_iter().find(|m| m.name == output_name))
            .map(|m| {
                (
                    m.origin_x,
                    m.origin_y,
                    if m.width > 0 { m.width } else { wl_ready.width },
                    if m.height > 0 {
                        m.height
                    } else {
                        wl_ready.height
                    },
                )
            })
            .unwrap_or((
                wl_ready.origin_x,
                wl_ready.origin_y,
                if wl_ready.width > 0 {
                    wl_ready.width
                } else {
                    req.width
                },
                if wl_ready.height > 0 {
                    wl_ready.height
                } else {
                    req.height
                },
            ));

        guard.insert(
            output_name.clone(),
            OwnedHeadlessOutput {
                output_name: output_name.clone(),
                width,
                height,
                refresh_hz: req.refresh_hz,
                origin_x,
                origin_y,
            },
        );
        tracing::info!(
            output = %output_name,
            width,
            height,
            refresh_hz = req.refresh_hz,
            origin_x,
            origin_y,
            "created Hyprland headless virtual display"
        );

        Ok(CreatedVirtualOutput {
            backend_handle_id: output_name.clone(),
            output_name: output_name.clone(),
            display_name: output_name,
            width,
            height,
            refresh_hz: req.refresh_hz,
            origin_x,
            origin_y,
            pipewire_node_id: None,
            supports_resize: true,
        })
    }

    fn resize_output(
        &self,
        backend_handle_id: &str,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<VirtualOutputResolution, VirtualDisplayError> {
        validate_hyprland_output_name(backend_handle_id)?;
        validate_virtual_geometry(width, height, refresh_hz)?;

        let mut guard = self.owned_outputs.lock().map_err(|_| {
            VirtualDisplayError::Ipc("Hyprland virtual output lock poisoned".to_owned())
        })?;
        let entry = guard
            .get_mut(backend_handle_id)
            .ok_or_else(|| VirtualDisplayError::NotFound(backend_handle_id.to_owned()))?;

        let mode_cmd = format!(
            "keyword monitor {},{}x{}@{},auto,1",
            entry.output_name, width, height, refresh_hz
        );
        self.send_ok_command(&mode_cmd)?;

        if let Ok(monitors) = self.query_monitors()
            && let Some(m) = monitors.into_iter().find(|m| m.name == entry.output_name)
        {
            entry.origin_x = m.origin_x;
            entry.origin_y = m.origin_y;
        }
        entry.width = width;
        entry.height = height;
        entry.refresh_hz = refresh_hz;
        tracing::info!(
            output = %entry.output_name,
            width,
            height,
            refresh_hz,
            "resized Hyprland headless virtual display"
        );
        Ok(VirtualOutputResolution {
            width: entry.width,
            height: entry.height,
            refresh_hz: entry.refresh_hz,
            origin_x: entry.origin_x,
            origin_y: entry.origin_y,
        })
    }

    fn capture_handle(
        &self,
        backend_handle_id: &str,
    ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError> {
        let guard = self.owned_outputs.lock().map_err(|_| {
            VirtualDisplayError::Ipc("Hyprland virtual output lock poisoned".to_owned())
        })?;
        let entry = guard
            .get(backend_handle_id)
            .ok_or_else(|| VirtualDisplayError::NotFound(backend_handle_id.to_owned()))?;
        Ok(VirtualDisplayCaptureHandle::WaylandOutput {
            output_name: entry.output_name.clone(),
        })
    }

    fn destroy_output(&self, backend_handle_id: &str) -> Result<(), VirtualDisplayError> {
        let removed = {
            let mut guard = self.owned_outputs.lock().map_err(|_| {
                VirtualDisplayError::Ipc("Hyprland virtual output lock poisoned".to_owned())
            })?;
            guard.remove(backend_handle_id)
        };
        let Some(entry) = removed else {
            return Err(VirtualDisplayError::NotFound(backend_handle_id.to_owned()));
        };
        let cmd = format!("output remove {}", entry.output_name);
        self.send_ok_command(&cmd)?;
        tracing::info!(
            output = %entry.output_name,
            "removed Hyprland headless virtual display"
        );
        Ok(())
    }

    fn destroy_all(&self) {
        let drained: Vec<OwnedHeadlessOutput> = match self.owned_outputs.lock() {
            Ok(mut guard) => {
                let items: Vec<OwnedHeadlessOutput> = guard.values().cloned().collect();
                guard.clear();
                items
            }
            Err(_) => return,
        };
        for entry in drained {
            self.rollback_remove(&entry.output_name);
        }
    }
}

// =============================================================================
// Backend 3: Sway native unprivileged headless virtual output IPC (`$SWAYSOCK`)
// =============================================================================

/// Resolve a live Sway `$SWAYSOCK` path from the environment.
pub fn resolve_sway_socket_from_env() -> Option<PathBuf> {
    let raw = std::env::var_os("SWAYSOCK")?;
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    if path.exists() && probe_sway_virtual_output_ipc_socket(&path) {
        Some(path)
    } else {
        None
    }
}

#[derive(Clone, Debug)]
struct SwayOutputSnapshot {
    name: String,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
}

/// Unprivileged Sway headless virtual output IPC provider (`i3-ipc` binary framing over `$SWAYSOCK`).
pub struct SwayVirtualOutputProvider {
    socket_path: PathBuf,
    ipc_timeout: Duration,
    readiness_timeout: Duration,
    wayland_waiter: Arc<dyn WaylandOutputReadinessWaiter>,
    owned_outputs: Mutex<BTreeMap<String, OwnedHeadlessOutput>>,
}

impl fmt::Debug for SwayVirtualOutputProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let owned_count = self.owned_outputs.lock().map(|m| m.len()).unwrap_or(0);
        f.debug_struct("SwayVirtualOutputProvider")
            .field("socket_path", &self.socket_path)
            .field("owned_outputs", &owned_count)
            .finish()
    }
}

impl SwayVirtualOutputProvider {
    pub fn detect_from_env() -> Option<Self> {
        let socket_path = resolve_sway_socket_from_env()?;
        Some(Self::with_socket(
            socket_path,
            Arc::new(RealWaylandOutputWaiter::from_env()),
        ))
    }

    pub fn with_socket(
        socket_path: PathBuf,
        wayland_waiter: Arc<dyn WaylandOutputReadinessWaiter>,
    ) -> Self {
        Self {
            socket_path,
            ipc_timeout: DEFAULT_IPC_TIMEOUT,
            readiness_timeout: DEFAULT_WAYLAND_READY_TIMEOUT,
            wayland_waiter,
            owned_outputs: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn with_readiness_timeout(mut self, timeout: Duration) -> Self {
        self.readiness_timeout = timeout;
        self
    }

    fn send_i3_ipc(
        &self,
        msg_type: u32,
        payload: &[u8],
    ) -> Result<serde_json::Value, VirtualDisplayError> {
        let mut stream = UnixStream::connect(&self.socket_path).map_err(|e| {
            VirtualDisplayError::Ipc(format!(
                "failed to connect to Sway i3-ipc socket '{}': {e}",
                self.socket_path.display()
            ))
        })?;
        let _ = stream.set_read_timeout(Some(self.ipc_timeout));
        let _ = stream.set_write_timeout(Some(self.ipc_timeout));

        let payload_len = u32::try_from(payload.len()).map_err(|_| {
            VirtualDisplayError::InvalidParam("i3-ipc payload exceeds u32::MAX".to_owned())
        })?;
        let mut req = Vec::with_capacity(14 + payload.len());
        req.extend_from_slice(I3_IPC_MAGIC);
        req.extend_from_slice(&payload_len.to_le_bytes());
        req.extend_from_slice(&msg_type.to_le_bytes());
        req.extend_from_slice(payload);
        stream.write_all(&req).map_err(|e| {
            VirtualDisplayError::Ipc(format!("failed to write Sway i3-ipc frame: {e}"))
        })?;

        let mut hdr = [0u8; 14];
        stream.read_exact(&mut hdr).map_err(|e| {
            VirtualDisplayError::Ipc(format!("failed to read Sway i3-ipc header: {e}"))
        })?;
        if &hdr[..6] != I3_IPC_MAGIC {
            return Err(VirtualDisplayError::Ipc(
                "invalid magic in Sway i3-ipc reply".to_owned(),
            ));
        }
        let reply_len = u32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
        let reply_type = u32::from_le_bytes([hdr[10], hdr[11], hdr[12], hdr[13]]);
        if reply_type != msg_type {
            return Err(VirtualDisplayError::Ipc(format!(
                "unexpected Sway i3-ipc reply type {reply_type} (expected {msg_type})"
            )));
        }
        if reply_len > MAX_IPC_RESPONSE_BYTES {
            return Err(VirtualDisplayError::Ipc(format!(
                "Sway i3-ipc reply exceeds size limit ({reply_len} bytes)"
            )));
        }
        let mut resp_payload = vec![0u8; reply_len];
        stream.read_exact(&mut resp_payload).map_err(|e| {
            VirtualDisplayError::Ipc(format!("failed to read Sway i3-ipc payload: {e}"))
        })?;
        serde_json::from_slice(&resp_payload).map_err(|e| {
            VirtualDisplayError::Ipc(format!("failed to parse Sway i3-ipc JSON reply: {e}"))
        })
    }

    fn run_command(&self, command: &str) -> Result<(), VirtualDisplayError> {
        let val = self.send_i3_ipc(I3_IPC_RUN_COMMAND, command.as_bytes())?;
        let arr = val.as_array().ok_or_else(|| {
            VirtualDisplayError::Ipc("Sway RUN_COMMAND did not return a JSON array".to_owned())
        })?;
        if arr.is_empty() {
            return Err(VirtualDisplayError::Ipc(format!(
                "Sway RUN_COMMAND '{command}' returned empty status array"
            )));
        }
        for item in arr {
            let ok = item
                .get("success")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !ok {
                let err_msg = item
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("command rejected");
                return Err(VirtualDisplayError::Ipc(format!(
                    "Sway RUN_COMMAND '{command}' failed: {err_msg}"
                )));
            }
        }
        Ok(())
    }

    fn query_outputs(&self) -> Result<Vec<SwayOutputSnapshot>, VirtualDisplayError> {
        let val = self.send_i3_ipc(I3_IPC_GET_OUTPUTS, b"")?;
        let arr = val.as_array().ok_or_else(|| {
            VirtualDisplayError::Ipc("Sway GET_OUTPUTS did not return a JSON array".to_owned())
        })?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let rect = item.get("rect");
            let origin_x = rect
                .and_then(|r| r.get("x"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0) as i32;
            let origin_y = rect
                .and_then(|r| r.get("y"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0) as i32;
            let width = rect
                .and_then(|r| r.get("width"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            let height = rect
                .and_then(|r| r.get("height"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            out.push(SwayOutputSnapshot {
                name: name.to_owned(),
                origin_x,
                origin_y,
                width,
                height,
            });
        }
        Ok(out)
    }

    fn unplug_or_disable_output(&self, output_name: &str) -> Result<(), VirtualDisplayError> {
        validate_sway_headless_name(output_name)?;
        let unplug_cmd = format!("output {output_name} unplug");
        match self.run_command(&unplug_cmd) {
            Ok(()) => Ok(()),
            Err(unplug_err) => {
                tracing::debug!(
                    output = output_name,
                    %unplug_err,
                    "Sway unplug command unsupported or failed; falling back to disable"
                );
                let disable_cmd = format!("output {output_name} disable");
                self.run_command(&disable_cmd).map_err(|disable_err| {
                    VirtualDisplayError::Ipc(format!(
                        "failed to remove Sway headless output '{output_name}': unplug=({unplug_err}), disable=({disable_err})"
                    ))
                })
            }
        }
    }
}

impl Drop for SwayVirtualOutputProvider {
    fn drop(&mut self) {
        self.destroy_all();
    }
}

impl VirtualOutputProvider for SwayVirtualOutputProvider {
    fn backend_kind(&self) -> VirtualDisplayBackendKind {
        VirtualDisplayBackendKind::SwayHeadlessIpc
    }

    fn create_output(
        &self,
        req: &VirtualOutputCreateRequest,
    ) -> Result<CreatedVirtualOutput, VirtualDisplayError> {
        validate_virtual_geometry(req.width, req.height, req.refresh_hz)?;

        let mut guard = self.owned_outputs.lock().map_err(|_| {
            VirtualDisplayError::Ipc("Sway virtual output lock poisoned".to_owned())
        })?;

        // 1) Snapshot pre-existing HEADLESS-* set before creating a new output.
        let before_outputs = self.query_outputs()?;
        let before_headless: BTreeSet<String> = before_outputs
            .iter()
            .filter(|o| o.name.starts_with("HEADLESS-"))
            .map(|o| o.name.clone())
            .collect();

        // 2) Ask Sway to create a new headless output.
        self.run_command("create_output")?;

        // 3) Diff GET_OUTPUTS to identify the exact new HEADLESS-<N> created by this call.
        let diff_deadline = Instant::now() + Duration::from_millis(600);
        let new_output_name = loop {
            let after_outputs = self.query_outputs()?;
            if let Some(found) = after_outputs.into_iter().find(|o| {
                o.name.starts_with("HEADLESS-")
                    && !before_headless.contains(&o.name)
                    && !guard.contains_key(&o.name)
            }) {
                break found.name;
            }
            if Instant::now() >= diff_deadline {
                return Err(VirtualDisplayError::Ipc(
                    "Sway create_output succeeded but no new HEADLESS-* output appeared in GET_OUTPUTS"
                        .to_owned(),
                ));
            }
            thread::sleep(Duration::from_millis(20));
        };
        validate_sway_headless_name(&new_output_name)?;

        // 4) Configure requested resolution and refresh rate.
        let res_cmd = format!(
            "output {new_output_name} resolution {}x{}@{}Hz enable",
            req.width, req.height, req.refresh_hz
        );
        if let Err(err) = self.run_command(&res_cmd) {
            let _ = self.unplug_or_disable_output(&new_output_name);
            return Err(err);
        }

        // 5) Wait for Wayland wl_output readiness before exposing to zero-copy capture.
        let wl_ready = match self
            .wayland_waiter
            .wait_for_output(&new_output_name, self.readiness_timeout)
        {
            Ok(ready) => ready,
            Err(err) => {
                tracing::warn!(
                    output = %new_output_name,
                    %err,
                    "Sway headless output did not become ready on Wayland; rolling back"
                );
                let _ = self.unplug_or_disable_output(&new_output_name);
                return Err(err);
            }
        };

        let (origin_x, origin_y, width, height) = self
            .query_outputs()
            .ok()
            .and_then(|list| list.into_iter().find(|o| o.name == new_output_name))
            .map(|o| {
                (
                    o.origin_x,
                    o.origin_y,
                    if o.width > 0 { o.width } else { wl_ready.width },
                    if o.height > 0 {
                        o.height
                    } else {
                        wl_ready.height
                    },
                )
            })
            .unwrap_or((
                wl_ready.origin_x,
                wl_ready.origin_y,
                if wl_ready.width > 0 {
                    wl_ready.width
                } else {
                    req.width
                },
                if wl_ready.height > 0 {
                    wl_ready.height
                } else {
                    req.height
                },
            ));

        guard.insert(
            new_output_name.clone(),
            OwnedHeadlessOutput {
                output_name: new_output_name.clone(),
                width,
                height,
                refresh_hz: req.refresh_hz,
                origin_x,
                origin_y,
            },
        );
        tracing::info!(
            output = %new_output_name,
            display_name = %req.requested_name,
            width,
            height,
            refresh_hz = req.refresh_hz,
            origin_x,
            origin_y,
            "created Sway headless virtual display"
        );

        Ok(CreatedVirtualOutput {
            backend_handle_id: new_output_name.clone(),
            output_name: new_output_name,
            display_name: req.requested_name.clone(),
            width,
            height,
            refresh_hz: req.refresh_hz,
            origin_x,
            origin_y,
            pipewire_node_id: None,
            supports_resize: true,
        })
    }

    fn resize_output(
        &self,
        backend_handle_id: &str,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<VirtualOutputResolution, VirtualDisplayError> {
        validate_sway_headless_name(backend_handle_id)?;
        validate_virtual_geometry(width, height, refresh_hz)?;

        let mut guard = self.owned_outputs.lock().map_err(|_| {
            VirtualDisplayError::Ipc("Sway virtual output lock poisoned".to_owned())
        })?;
        let entry = guard
            .get_mut(backend_handle_id)
            .ok_or_else(|| VirtualDisplayError::NotFound(backend_handle_id.to_owned()))?;

        let cmd = format!(
            "output {} resolution {}x{}@{}Hz",
            entry.output_name, width, height, refresh_hz
        );
        self.run_command(&cmd)?;

        if let Ok(outputs) = self.query_outputs()
            && let Some(o) = outputs.into_iter().find(|o| o.name == entry.output_name)
        {
            entry.origin_x = o.origin_x;
            entry.origin_y = o.origin_y;
        }
        entry.width = width;
        entry.height = height;
        entry.refresh_hz = refresh_hz;
        tracing::info!(
            output = %entry.output_name,
            width,
            height,
            refresh_hz,
            "resized Sway headless virtual display"
        );
        Ok(VirtualOutputResolution {
            width: entry.width,
            height: entry.height,
            refresh_hz: entry.refresh_hz,
            origin_x: entry.origin_x,
            origin_y: entry.origin_y,
        })
    }

    fn capture_handle(
        &self,
        backend_handle_id: &str,
    ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError> {
        let guard = self.owned_outputs.lock().map_err(|_| {
            VirtualDisplayError::Ipc("Sway virtual output lock poisoned".to_owned())
        })?;
        let entry = guard
            .get(backend_handle_id)
            .ok_or_else(|| VirtualDisplayError::NotFound(backend_handle_id.to_owned()))?;
        Ok(VirtualDisplayCaptureHandle::WaylandOutput {
            output_name: entry.output_name.clone(),
        })
    }

    fn destroy_output(&self, backend_handle_id: &str) -> Result<(), VirtualDisplayError> {
        let removed = {
            let mut guard = self.owned_outputs.lock().map_err(|_| {
                VirtualDisplayError::Ipc("Sway virtual output lock poisoned".to_owned())
            })?;
            guard.remove(backend_handle_id)
        };
        let Some(entry) = removed else {
            return Err(VirtualDisplayError::NotFound(backend_handle_id.to_owned()));
        };
        self.unplug_or_disable_output(&entry.output_name)?;
        tracing::info!(
            output = %entry.output_name,
            "removed Sway headless virtual display"
        );
        Ok(())
    }

    fn destroy_all(&self) {
        let drained: Vec<OwnedHeadlessOutput> = match self.owned_outputs.lock() {
            Ok(mut guard) => {
                let items: Vec<OwnedHeadlessOutput> = guard.values().cloned().collect();
                guard.clear();
                items
            }
            Err(_) => return,
        };
        for entry in drained {
            if let Err(err) = self.unplug_or_disable_output(&entry.output_name) {
                tracing::warn!(
                    output = %entry.output_name,
                    %err,
                    "failed to clean up Sway headless virtual display on teardown"
                );
            }
        }
    }
}

// =============================================================================
// Unified `VirtualDisplayManager`
// =============================================================================

/// Record of an active virtual display managed by `VirtualDisplayManager`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedVirtualDisplay {
    pub desc: VirtualDisplayDesc,
    pub display_name: String,
    pub output_name: String,
    pub backend_handle_id: String,
    pub backend_kind: VirtualDisplayBackendKind,
    pub pipewire_node_id: Option<u32>,
    pub supports_resize: bool,
}

/// Session-aware coordinator over a standard `VirtualOutputProvider`.
///
/// Guarantees automatic cleanup of all session-created virtual outputs on `close_display`,
/// `close_all`, session teardown, or `Drop`.
pub struct VirtualDisplayManager {
    provider: Option<Arc<dyn VirtualOutputProvider>>,
    active: Mutex<BTreeMap<String, ManagedVirtualDisplay>>,
}

impl fmt::Debug for VirtualDisplayManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let active_count = self.active.lock().map(|m| m.len()).unwrap_or(0);
        f.debug_struct("VirtualDisplayManager")
            .field("backend", &self.backend_name())
            .field("active_count", &active_count)
            .finish()
    }
}

impl VirtualDisplayManager {
    /// Construct an unavailable manager (honestly rejects all creation requests).
    pub fn unavailable() -> Self {
        Self {
            provider: None,
            active: Mutex::new(BTreeMap::new()),
        }
    }

    /// Construct a manager backed by an explicit standard `VirtualOutputProvider`.
    pub fn with_provider(provider: Arc<dyn VirtualOutputProvider>) -> Self {
        Self {
            provider: Some(provider),
            active: Mutex::new(BTreeMap::new()),
        }
    }

    /// Auto-detect an available standard unprivileged virtual output provider from probed
    /// `HostCapabilities` and ambient Wayland/IPC sockets.
    ///
    /// Strictly returns `Self::unavailable()` on compositors without standard dynamic virtual
    /// output support (e.g., niri 26.04).
    pub fn detect_auto(caps: &HostCapabilities) -> Self {
        let dp = &caps.desktop_portal;
        if !dp.supports_virtual_display() {
            return Self::unavailable();
        }

        // Prefer non-interactive native headless IPC when a verified compositor IPC socket exists.
        if dp.compositor_virtual_output_ipc {
            if let Some(hypr) = HyprlandVirtualOutputProvider::detect_from_env() {
                tracing::info!(
                    backend = hypr.backend_name(),
                    "initialized standard dynamic virtual display provider"
                );
                return Self::with_provider(Arc::new(hypr));
            }
            if let Some(sway) = SwayVirtualOutputProvider::detect_from_env() {
                tracing::info!(
                    backend = sway.backend_name(),
                    "initialized standard dynamic virtual display provider"
                );
                return Self::with_provider(Arc::new(sway));
            }
        }

        // Otherwise use XDG Desktop Portal ScreenCast VIRTUAL (SourceType = 4) when advertised.
        if dp.screencast_virtual_source {
            let portal = PortalVirtualOutputProvider::new_session_bus(true, true);
            tracing::info!(
                backend = portal.backend_name(),
                "initialized standard dynamic virtual display provider"
            );
            return Self::with_provider(Arc::new(portal));
        }

        Self::unavailable()
    }

    pub fn is_available(&self) -> bool {
        self.provider.is_some()
    }

    pub fn backend_kind(&self) -> Option<VirtualDisplayBackendKind> {
        self.provider.as_ref().map(|p| p.backend_kind())
    }

    pub fn backend_name(&self) -> Option<&'static str> {
        self.provider.as_ref().map(|p| p.backend_name())
    }

    pub fn active_count(&self) -> usize {
        self.active.lock().map(|m| m.len()).unwrap_or(0)
    }

    pub fn active_displays(&self) -> Vec<ManagedVirtualDisplay> {
        self.active
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn get(&self, display_id: &str) -> Option<ManagedVirtualDisplay> {
        self.active
            .lock()
            .ok()
            .and_then(|m| m.get(display_id).cloned())
    }

    pub fn create_display(
        &self,
        display_id: &str,
        req: &VirtualOutputCreateRequest,
    ) -> Result<ManagedVirtualDisplay, VirtualDisplayError> {
        let Some(provider) = self.provider.as_ref() else {
            return Err(VirtualDisplayError::Unsupported);
        };
        {
            let guard = self.active.lock().map_err(|_| {
                VirtualDisplayError::Ipc("virtual display manager lock poisoned".to_owned())
            })?;
            if guard.len() >= MAX_ACTIVE_VIRTUAL_DISPLAYS {
                return Err(VirtualDisplayError::LimitReached(
                    MAX_ACTIVE_VIRTUAL_DISPLAYS,
                ));
            }
        }

        let created = run_blocking_friendly(|| provider.create_output(req))?;
        let managed = ManagedVirtualDisplay {
            desc: VirtualDisplayDesc {
                display_id: display_id.to_owned(),
                width: created.width,
                height: created.height,
                frame_rate: created.refresh_hz,
                position_x: created.origin_x,
                position_y: created.origin_y,
                rotation: 0,
            },
            display_name: created.display_name,
            output_name: created.output_name,
            backend_handle_id: created.backend_handle_id.clone(),
            backend_kind: provider.backend_kind(),
            pipewire_node_id: created.pipewire_node_id,
            supports_resize: created.supports_resize,
        };

        let mut guard = self.active.lock().map_err(|_| {
            let _ = provider.destroy_output(&created.backend_handle_id);
            VirtualDisplayError::Ipc("virtual display manager lock poisoned".to_owned())
        })?;
        if guard.len() >= MAX_ACTIVE_VIRTUAL_DISPLAYS {
            let _ = provider.destroy_output(&created.backend_handle_id);
            return Err(VirtualDisplayError::LimitReached(
                MAX_ACTIVE_VIRTUAL_DISPLAYS,
            ));
        }
        guard.insert(display_id.to_owned(), managed.clone());
        Ok(managed)
    }

    pub fn resize_display(
        &self,
        display_id: &str,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<ManagedVirtualDisplay, VirtualDisplayError> {
        let Some(provider) = self.provider.as_ref() else {
            return Err(VirtualDisplayError::Unsupported);
        };
        let handle_id = {
            let guard = self.active.lock().map_err(|_| {
                VirtualDisplayError::Ipc("virtual display manager lock poisoned".to_owned())
            })?;
            guard
                .get(display_id)
                .map(|m| m.backend_handle_id.clone())
                .ok_or_else(|| VirtualDisplayError::NotFound(display_id.to_owned()))?
        };

        let applied = run_blocking_friendly(|| {
            provider.resize_output(&handle_id, width, height, refresh_hz)
        })?;

        let mut guard = self.active.lock().map_err(|_| {
            VirtualDisplayError::Ipc("virtual display manager lock poisoned".to_owned())
        })?;
        let entry = guard
            .get_mut(display_id)
            .ok_or_else(|| VirtualDisplayError::NotFound(display_id.to_owned()))?;
        entry.desc.width = applied.width;
        entry.desc.height = applied.height;
        entry.desc.frame_rate = applied.refresh_hz;
        entry.desc.position_x = applied.origin_x;
        entry.desc.position_y = applied.origin_y;
        Ok(entry.clone())
    }

    pub fn capture_handle(
        &self,
        display_id: &str,
    ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError> {
        let Some(provider) = self.provider.as_ref() else {
            return Err(VirtualDisplayError::Unsupported);
        };
        let handle_id = {
            let guard = self.active.lock().map_err(|_| {
                VirtualDisplayError::Ipc("virtual display manager lock poisoned".to_owned())
            })?;
            guard
                .get(display_id)
                .map(|m| m.backend_handle_id.clone())
                .ok_or_else(|| VirtualDisplayError::NotFound(display_id.to_owned()))?
        };
        provider.capture_handle(&handle_id)
    }

    pub fn close_display(
        &self,
        display_id: &str,
    ) -> Result<Option<ManagedVirtualDisplay>, VirtualDisplayError> {
        let removed = {
            let mut guard = self.active.lock().map_err(|_| {
                VirtualDisplayError::Ipc("virtual display manager lock poisoned".to_owned())
            })?;
            guard.remove(display_id)
        };
        let Some(entry) = removed else {
            return Ok(None);
        };
        if let Some(provider) = self.provider.as_ref() {
            run_blocking_friendly(|| provider.destroy_output(&entry.backend_handle_id))?;
        }
        Ok(Some(entry))
    }

    pub fn close_all(&self) {
        let removed: Vec<ManagedVirtualDisplay> = match self.active.lock() {
            Ok(mut guard) => {
                let items: Vec<ManagedVirtualDisplay> = guard.values().cloned().collect();
                guard.clear();
                items
            }
            Err(_) => Vec::new(),
        };
        if let Some(provider) = self.provider.as_ref() {
            run_blocking_friendly(|| {
                for item in removed {
                    if let Err(err) = provider.destroy_output(&item.backend_handle_id) {
                        tracing::warn!(
                            display_id = %item.desc.display_id,
                            output = %item.output_name,
                            %err,
                            "failed to destroy virtual display during session cleanup"
                        );
                    }
                }
                provider.destroy_all();
            });
        }
    }
}

impl Drop for VirtualDisplayManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

/// Check that a filesystem socket path resolves safely (used by capability probes and tests).
pub fn is_safe_socket_path(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.exists()
}
