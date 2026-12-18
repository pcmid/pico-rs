#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use pico_agent::virtual_display::{
    CreatedVirtualOutput, VirtualDisplayBackendKind, VirtualDisplayCaptureHandle,
    VirtualDisplayError, VirtualOutputCreateRequest, VirtualOutputProvider,
    VirtualOutputResolution, validate_virtual_geometry,
};

#[derive(Clone, Debug)]
struct InMemoryOutputState {
    output_name: String,
    width: u32,
    height: u32,
    refresh_hz: u32,
    origin_x: i32,
    origin_y: i32,
}

/// Lightweight in-memory `VirtualOutputProvider` for isolated protocol/streaming E2E tests
/// that need deterministic virtual-display semantics without host compositor sockets.
#[derive(Debug, Default)]
pub struct InMemoryVirtualOutputProvider {
    next_seq: AtomicU32,
    outputs: Mutex<BTreeMap<String, InMemoryOutputState>>,
    pub created_names: Mutex<Vec<String>>,
    pub resized_ops: Mutex<Vec<(String, u32, u32, u32)>>,
    pub destroyed_names: Mutex<Vec<String>>,
}

impl InMemoryVirtualOutputProvider {
    pub fn new() -> Self {
        Self::default()
    }
}

impl VirtualOutputProvider for InMemoryVirtualOutputProvider {
    fn backend_kind(&self) -> VirtualDisplayBackendKind {
        VirtualDisplayBackendKind::HyprlandHeadlessIpc
    }

    fn backend_name(&self) -> &'static str {
        "In-Memory Test Virtual Output Provider"
    }

    fn create_output(
        &self,
        req: &VirtualOutputCreateRequest,
    ) -> Result<CreatedVirtualOutput, VirtualDisplayError> {
        validate_virtual_geometry(req.width, req.height, req.refresh_hz)?;
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let output_name = if req.requested_name.is_empty() {
            format!("PICODisplay{seq}")
        } else {
            req.requested_name.clone()
        };
        let mut guard = self.outputs.lock().unwrap();
        guard.insert(
            output_name.clone(),
            InMemoryOutputState {
                output_name: output_name.clone(),
                width: req.width,
                height: req.height,
                refresh_hz: req.refresh_hz,
                origin_x: req.origin_x,
                origin_y: req.origin_y,
            },
        );
        self.created_names.lock().unwrap().push(output_name.clone());
        Ok(CreatedVirtualOutput {
            backend_handle_id: output_name.clone(),
            output_name: output_name.clone(),
            display_name: output_name,
            width: req.width,
            height: req.height,
            refresh_hz: req.refresh_hz,
            origin_x: req.origin_x,
            origin_y: req.origin_y,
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
        validate_virtual_geometry(width, height, refresh_hz)?;
        let mut guard = self.outputs.lock().unwrap();
        let entry = guard
            .get_mut(backend_handle_id)
            .ok_or_else(|| VirtualDisplayError::NotFound(backend_handle_id.to_owned()))?;
        entry.width = width;
        entry.height = height;
        entry.refresh_hz = refresh_hz;
        self.resized_ops.lock().unwrap().push((
            backend_handle_id.to_owned(),
            width,
            height,
            refresh_hz,
        ));
        Ok(VirtualOutputResolution {
            width,
            height,
            refresh_hz,
            origin_x: entry.origin_x,
            origin_y: entry.origin_y,
        })
    }

    fn capture_handle(
        &self,
        backend_handle_id: &str,
    ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError> {
        let guard = self.outputs.lock().unwrap();
        if !guard.contains_key(backend_handle_id) {
            return Err(VirtualDisplayError::NotFound(backend_handle_id.to_owned()));
        }
        Err(VirtualDisplayError::Unsupported)
    }

    fn destroy_output(&self, backend_handle_id: &str) -> Result<(), VirtualDisplayError> {
        let mut guard = self.outputs.lock().unwrap();
        if guard.remove(backend_handle_id).is_none() {
            return Err(VirtualDisplayError::NotFound(backend_handle_id.to_owned()));
        }
        self.destroyed_names
            .lock()
            .unwrap()
            .push(backend_handle_id.to_owned());
        Ok(())
    }

    fn destroy_all(&self) {
        let mut guard = self.outputs.lock().unwrap();
        let keys: Vec<String> = guard.keys().cloned().collect();
        guard.clear();
        let mut destroyed = self.destroyed_names.lock().unwrap();
        for key in keys {
            destroyed.push(key);
        }
    }
}
