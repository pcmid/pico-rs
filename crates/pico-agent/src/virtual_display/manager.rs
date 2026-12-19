use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use pico_ipc::control::{HostCapabilities, VirtualDisplayDesc};

use super::hyprland::HyprlandVirtualOutputProvider;
use super::portal::{PortalVirtualOutputProvider, run_blocking_friendly};
use super::sway::SwayVirtualOutputProvider;
use super::types::{
    MAX_ACTIVE_VIRTUAL_DISPLAYS, VirtualDisplayBackendKind, VirtualDisplayCaptureHandle,
    VirtualDisplayError, VirtualOutputCreateRequest, VirtualOutputProvider,
};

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
                    target: super::LOG_TARGET,
                    backend = hypr.backend_name(),
                    "initialized standard dynamic virtual display provider"
                );
                return Self::with_provider(Arc::new(hypr));
            }
            if let Some(sway) = SwayVirtualOutputProvider::detect_from_env() {
                tracing::info!(
                    target: super::LOG_TARGET,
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
                target: super::LOG_TARGET,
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
                            target: super::LOG_TARGET,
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
