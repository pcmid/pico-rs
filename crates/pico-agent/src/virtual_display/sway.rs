use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::capabilities::probe_sway_virtual_output_ipc_socket;

use super::hyprland::OwnedHeadlessOutput;
use super::types::{
    CreatedVirtualOutput, DEFAULT_IPC_TIMEOUT, DEFAULT_WAYLAND_READY_TIMEOUT, I3_IPC_GET_OUTPUTS,
    I3_IPC_MAGIC, I3_IPC_RUN_COMMAND, MAX_IPC_RESPONSE_BYTES, RealWaylandOutputWaiter,
    VirtualDisplayBackendKind, VirtualDisplayCaptureHandle, VirtualDisplayError,
    VirtualOutputCreateRequest, VirtualOutputProvider, VirtualOutputResolution,
    WaylandOutputReadinessWaiter, validate_sway_headless_name, validate_virtual_geometry,
};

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
                    target: super::LOG_TARGET,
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
                    target: super::LOG_TARGET,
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
            target: super::LOG_TARGET,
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
            target: super::LOG_TARGET,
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
            target: super::LOG_TARGET,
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
                    target: super::LOG_TARGET,
                    output = %entry.output_name,
                    %err,
                    "failed to clean up Sway headless virtual display on teardown"
                );
            }
        }
    }
}
