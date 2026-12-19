use std::collections::BTreeMap;

use wayland_client::protocol::{wl_callback, wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::drm_lease::v1::client::{
    wp_drm_lease_connector_v1, wp_drm_lease_device_v1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

use super::wayland_probe::{
    WaylandOutputInfo, WaylandOutputMode, WaylandProbeResult, WaylandProbeScope,
};

pub(super) struct TrackedWaylandOutput {
    pub(super) proxy: wl_output::WlOutput,
    pub(super) xdg_proxy: Option<zxdg_output_v1::ZxdgOutputV1>,
    pub(super) bound_version: u32,
    pub(super) wl_done: bool,
    pub(super) info: WaylandOutputInfo,
}

pub(super) struct WaylandProbeState {
    pub(super) scope: WaylandProbeScope,
    pub(super) live_hotplug: bool,
    pub(super) sync_stage_done: u8,
    pub(super) has_ext_copy_capture_mgr: bool,
    pub(super) has_ext_output_source_mgr: bool,
    pub(super) pending_drm_leases: Vec<(u32, u32)>,
    pub(super) pending_outputs: Vec<(u32, u32)>,
    pub(super) pending_xdg_mgr: Option<(u32, u32)>,
    pub(super) xdg_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    pub(super) lease_devices: Vec<wp_drm_lease_device_v1::WpDrmLeaseDeviceV1>,
    pub(super) lease_connectors: Vec<wp_drm_lease_connector_v1::WpDrmLeaseConnectorV1>,
    pub(super) outputs: BTreeMap<u32, TrackedWaylandOutput>,
    pub(super) result: WaylandProbeResult,
}

impl WaylandProbeState {
    pub(super) fn new(scope: WaylandProbeScope) -> Self {
        Self {
            scope,
            live_hotplug: false,
            sync_stage_done: 0,
            has_ext_copy_capture_mgr: false,
            has_ext_output_source_mgr: false,
            pending_drm_leases: Vec::new(),
            pending_outputs: Vec::new(),
            pending_xdg_mgr: None,
            xdg_mgr: None,
            lease_devices: Vec::new(),
            lease_connectors: Vec::new(),
            outputs: BTreeMap::new(),
            result: WaylandProbeResult {
                connected: true,
                ..WaylandProbeResult::default()
            },
        }
    }

    pub(super) fn bind_output(
        &mut self,
        registry: &wl_registry::WlRegistry,
        qh: &QueueHandle<Self>,
        global_name: u32,
        version: u32,
    ) {
        if self.outputs.contains_key(&global_name) {
            return;
        }
        let ver = version.clamp(1, 4);
        let proxy = registry.bind::<wl_output::WlOutput, _, _>(global_name, ver, qh, global_name);
        let xdg_proxy = self
            .xdg_mgr
            .as_ref()
            .map(|mgr| mgr.get_xdg_output(&proxy, qh, global_name));
        self.outputs.insert(
            global_name,
            TrackedWaylandOutput {
                proxy,
                xdg_proxy,
                bound_version: ver,
                wl_done: ver < 2,
                info: WaylandOutputInfo {
                    global_name,
                    scale: 1,
                    ..WaylandOutputInfo::default()
                },
            },
        );
    }

    pub(super) fn bind_initial_targets(
        &mut self,
        registry: &wl_registry::WlRegistry,
        qh: &QueueHandle<Self>,
    ) -> bool {
        let mut bound_any = false;
        if self.scope == WaylandProbeScope::Full {
            for (name, ver) in std::mem::take(&mut self.pending_drm_leases) {
                let dev = registry.bind::<wp_drm_lease_device_v1::WpDrmLeaseDeviceV1, _, _>(
                    name,
                    ver,
                    qh,
                    (),
                );
                self.lease_devices.push(dev);
                bound_any = true;
            }
        } else {
            self.pending_drm_leases.clear();
        }

        if matches!(
            self.scope,
            WaylandProbeScope::Full | WaylandProbeScope::OutputsOnly
        ) {
            let pending_outputs = std::mem::take(&mut self.pending_outputs);
            if (!pending_outputs.is_empty() || self.live_hotplug)
                && self.xdg_mgr.is_none()
                && let Some((mgr_name, mgr_ver)) = self.pending_xdg_mgr.take()
            {
                let mgr = registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                    mgr_name,
                    mgr_ver,
                    qh,
                    (),
                );
                self.xdg_mgr = Some(mgr);
                bound_any = true;
            }
            for (name, ver) in pending_outputs {
                self.bind_output(registry, qh, name, ver);
                bound_any = true;
            }
        } else {
            self.pending_outputs.clear();
        }
        bound_any
    }

    pub(super) fn finalize_result(&mut self) -> WaylandProbeResult {
        self.result.wayland_image_copy_capture =
            self.has_ext_copy_capture_mgr && self.has_ext_output_source_mgr;
        self.result.outputs = self.outputs.values().map(|o| o.info.clone()).collect();
        self.result.clone()
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandProbeState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_data_device_manager"
                | "zwlr_data_control_manager_v1"
                | "ext_data_control_manager_v1" => {
                    state.result.has_clipboard_protocol = true;
                }
                "zwp_linux_dmabuf_v1" => {
                    state.result.has_linux_dmabuf = true;
                }
                "ext_image_copy_capture_manager_v1" => {
                    state.has_ext_copy_capture_mgr = true;
                    state.result.wayland_image_copy_capture =
                        state.has_ext_copy_capture_mgr && state.has_ext_output_source_mgr;
                }
                "ext_output_image_capture_source_manager_v1" => {
                    state.has_ext_output_source_mgr = true;
                    state.result.wayland_image_copy_capture =
                        state.has_ext_copy_capture_mgr && state.has_ext_output_source_mgr;
                }
                "zwlr_screencopy_manager_v1" => {
                    state.result.wayland_wlr_screencopy = true;
                }
                "zwlr_virtual_pointer_manager_v1" => {
                    state.result.wayland_virtual_pointer = true;
                }
                "zwp_virtual_keyboard_manager_v1" => {
                    state.result.wayland_virtual_keyboard = true;
                }
                "wp_drm_lease_device_v1" => {
                    state.result.drm_lease_available = true;
                    if !state.live_hotplug {
                        state.pending_drm_leases.push((name, version.min(1)));
                    }
                }
                "zxdg_output_manager_v1" => {
                    let ver = version.clamp(1, 3);
                    if state.live_hotplug && state.xdg_mgr.is_none() {
                        let mgr = registry
                            .bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                                name,
                                ver,
                                qh,
                                (),
                            );
                        for (&out_global, tracked) in &mut state.outputs {
                            if tracked.xdg_proxy.is_none() {
                                tracked.xdg_proxy =
                                    Some(mgr.get_xdg_output(&tracked.proxy, qh, out_global));
                            }
                        }
                        state.xdg_mgr = Some(mgr);
                    } else if state.pending_xdg_mgr.is_none() {
                        state.pending_xdg_mgr = Some((name, ver));
                    }
                }
                "wl_output" => {
                    if state.live_hotplug {
                        state.bind_output(registry, qh, name, version);
                    } else {
                        state.pending_outputs.push((name, version));
                    }
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(removed) = state.outputs.remove(&name) {
                    if let Some(xdg) = removed.xdg_proxy {
                        xdg.destroy();
                    }
                    if removed.bound_version >= 3 {
                        removed.proxy.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, u8> for WaylandProbeState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        &stage: &u8,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) && stage > state.sync_stage_done {
            state.sync_stage_done = stage;
        }
    }
}

impl Dispatch<wp_drm_lease_device_v1::WpDrmLeaseDeviceV1, ()> for WaylandProbeState {
    fn event(
        state: &mut Self,
        _: &wp_drm_lease_device_v1::WpDrmLeaseDeviceV1,
        event: wp_drm_lease_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_drm_lease_device_v1::Event::DrmFd { fd } => {
                drop(fd);
            }
            wp_drm_lease_device_v1::Event::Connector { id } => {
                state.result.leasable_connector_count =
                    state.result.leasable_connector_count.saturating_add(1);
                state.lease_connectors.push(id);
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(
        WaylandProbeState,
        wp_drm_lease_device_v1::WpDrmLeaseDeviceV1,
        [
            wp_drm_lease_device_v1::EVT_CONNECTOR_OPCODE => (
                wp_drm_lease_connector_v1::WpDrmLeaseConnectorV1,
                ()
            ),
        ]
    );
}

impl Dispatch<wl_output::WlOutput, u32> for WaylandProbeState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        &global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.outputs.get_mut(&global_name) else {
            return;
        };
        let info = &mut entry.info;
        match event {
            wl_output::Event::Geometry {
                x,
                y,
                make,
                model,
                transform,
                ..
            } => {
                info.origin_x = x;
                info.origin_y = y;
                info.make = make;
                info.model = model;
                info.transform = u32::from(transform) as i32;
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                refresh,
            } => {
                if width > 0 && height > 0 {
                    let refresh_hz = if refresh > 0 {
                        ((refresh as u64).saturating_add(500) / 1000).max(1) as u32
                    } else {
                        60
                    };
                    let (is_current, is_preferred) = match flags {
                        WEnum::Value(f) => (
                            f.contains(wl_output::Mode::Current),
                            f.contains(wl_output::Mode::Preferred),
                        ),
                        WEnum::Unknown(raw) => ((raw & 0x1) != 0, (raw & 0x2) != 0),
                    };
                    info.modes.push(WaylandOutputMode {
                        width: width as u32,
                        height: height as u32,
                        refresh_hz,
                        is_current,
                        is_preferred,
                    });
                }
            }
            wl_output::Event::Scale { factor } => {
                if factor > 0 {
                    info.scale = factor;
                }
            }
            wl_output::Event::Name { name } if !name.is_empty() => {
                info.name = Some(name);
            }
            wl_output::Event::Description { description } if !description.is_empty() => {
                info.description = Some(description);
            }
            wl_output::Event::Done => {
                entry.wl_done = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for WaylandProbeState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.outputs.get_mut(&global_name) else {
            return;
        };
        let info = &mut entry.info;
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                info.logical_origin = Some((x, y));
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                if width > 0 && height > 0 {
                    info.logical_size = Some((width as u32, height as u32));
                }
            }
            zxdg_output_v1::Event::Name { name } if !name.is_empty() && info.name.is_none() => {
                info.name = Some(name);
            }
            zxdg_output_v1::Event::Description { description }
                if !description.is_empty() && info.description.is_none() =>
            {
                info.description = Some(description);
            }
            _ => {}
        }
    }
}

delegate_noop!(WaylandProbeState: ignore wp_drm_lease_connector_v1::WpDrmLeaseConnectorV1);
delegate_noop!(WaylandProbeState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
