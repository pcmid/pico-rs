use std::collections::HashMap;
use std::fmt;
use std::os::fd::OwnedFd;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use zbus::zvariant::OwnedObjectPath;

use super::portal_worker::run_portal_worker_loop;
use super::types::{
    CreatedVirtualOutput, DEFAULT_PORTAL_NON_INTERACTIVE_TIMEOUT, DEFAULT_PORTAL_START_TIMEOUT,
    VirtualDisplayBackendKind, VirtualDisplayCaptureHandle, VirtualDisplayError,
    VirtualOutputCreateRequest, VirtualOutputProvider, VirtualOutputResolution, dup_fd_cloexec,
    validate_virtual_geometry,
};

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

pub(super) struct PortalVirtualSessionEntry {
    pub(super) session_handle: OwnedObjectPath,
    pub(super) node_id: u32,
    pub(super) pw_fd: OwnedFd,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) refresh_hz: u32,
    pub(super) origin_x: i32,
    pub(super) origin_y: i32,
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

pub(super) enum PortalWorkerCmd {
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

pub(super) fn run_blocking_friendly<F, R>(f: F) -> R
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
            target: super::LOG_TARGET,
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
            target: super::LOG_TARGET,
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
            target: super::LOG_TARGET,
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
                target: super::LOG_TARGET,
                node_id,
                session = %handle_id,
                "cleaned up XDG ScreenCast Portal VIRTUAL display on teardown"
            );
        }
    }
}
