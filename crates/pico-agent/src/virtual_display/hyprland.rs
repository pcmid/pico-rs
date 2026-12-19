use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::capabilities::probe_hyprland_virtual_output_ipc_socket;

use super::types::{
    CreatedVirtualOutput, DEFAULT_IPC_TIMEOUT, DEFAULT_WAYLAND_READY_TIMEOUT,
    MAX_ACTIVE_VIRTUAL_DISPLAYS, MAX_IPC_RESPONSE_BYTES, RealWaylandOutputWaiter,
    VirtualDisplayBackendKind, VirtualDisplayCaptureHandle, VirtualDisplayError,
    VirtualOutputCreateRequest, VirtualOutputProvider, VirtualOutputResolution,
    WaylandOutputReadinessWaiter, validate_hyprland_output_name, validate_virtual_geometry,
};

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
pub(super) struct OwnedHeadlessOutput {
    pub(super) output_name: String,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) refresh_hz: u32,
    pub(super) origin_x: i32,
    pub(super) origin_y: i32,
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
            tracing::warn!(target: super::LOG_TARGET, output = name, %err, "rollback Hyprland headless output removal failed");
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
                    target: super::LOG_TARGET,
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
            target: super::LOG_TARGET,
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
            target: super::LOG_TARGET,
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
            target: super::LOG_TARGET,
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
