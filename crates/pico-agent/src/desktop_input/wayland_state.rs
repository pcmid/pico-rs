use std::collections::{BTreeMap, BTreeSet};

use wayland_client::protocol::{wl_output, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

use super::types::DisplayTargetGeometry;

// =============================================================================
// Tier 1: Native Wayland virtual pointer (wlr v1/v2) + virtual keyboard (misc v1)
// =============================================================================

#[derive(Clone, Debug)]
pub(super) struct WaylandOutputTrack {
    pub(super) output: wl_output::WlOutput,
    pub(super) xdg_output: Option<zxdg_output_v1::ZxdgOutputV1>,
    pub(super) name: Option<String>,
    pub(super) origin_x: i32,
    pub(super) origin_y: i32,
    pub(super) width: u32,
    pub(super) height: u32,
}

pub(super) struct WaylandVirtualInputState {
    pub(super) seat: Option<wl_seat::WlSeat>,
    pub(super) xdg_output_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    pub(super) pointer_mgr: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
    pub(super) pointer_mgr_version: u32,
    pub(super) keyboard_mgr: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    pub(super) outputs: BTreeMap<u32, WaylandOutputTrack>,
}

impl WaylandVirtualInputState {
    pub(super) fn new() -> Self {
        Self {
            seat: None,
            xdg_output_mgr: None,
            pointer_mgr: None,
            pointer_mgr_version: 0,
            keyboard_mgr: None,
            outputs: BTreeMap::new(),
        }
    }

    pub(super) fn effective_displays(&self) -> Vec<DisplayTargetGeometry> {
        let mut used_ids = BTreeSet::new();
        self.outputs
            .iter()
            .enumerate()
            .map(|(idx, (_, out))| {
                let cname = out
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("wl_output_{idx}"));
                let display_id =
                    crate::capabilities::stable_physical_display_id(&cname, &mut used_ids);
                DisplayTargetGeometry {
                    display_id,
                    connector_name: cname,
                    origin_x: out.origin_x,
                    origin_y: out.origin_y,
                    width: out.width.max(1),
                    height: out.height.max(1),
                }
            })
            .collect()
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandVirtualInputState {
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
                "wl_seat" if state.seat.is_none() => {
                    let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(5), qh, ());
                    state.seat = Some(seat);
                }
                "wl_output" => {
                    let output =
                        registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, name);
                    let xdg_output = state
                        .xdg_output_mgr
                        .as_ref()
                        .map(|mgr| mgr.get_xdg_output(&output, qh, name));
                    state.outputs.insert(
                        name,
                        WaylandOutputTrack {
                            output,
                            xdg_output,
                            name: None,
                            origin_x: 0,
                            origin_y: 0,
                            width: 1920,
                            height: 1080,
                        },
                    );
                }
                "zxdg_output_manager_v1" if state.xdg_output_mgr.is_none() => {
                    let mgr = registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    );
                    state.xdg_output_mgr = Some(mgr);
                }
                "zwlr_virtual_pointer_manager_v1" if state.pointer_mgr.is_none() => {
                    let bind_ver = version.clamp(1, 2);
                    let mgr = registry
                        .bind::<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, _, _>(
                            name,
                            bind_ver,
                            qh,
                            (),
                        );
                    state.pointer_mgr = Some(mgr);
                    state.pointer_mgr_version = bind_ver;
                }
                "zwp_virtual_keyboard_manager_v1" if state.keyboard_mgr.is_none() => {
                    let mgr = registry
                        .bind::<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, _, _>(
                            name,
                            1,
                            qh,
                            (),
                        );
                    state.keyboard_mgr = Some(mgr);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(removed) = state.outputs.remove(&name) {
                    if let Some(xdg) = removed.xdg_output {
                        xdg.destroy();
                    }
                    removed.output.release();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for WaylandVirtualInputState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        &global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(track) = state.outputs.get_mut(&global_name) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                if track.xdg_output.is_none() {
                    track.origin_x = x;
                    track.origin_y = y;
                }
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                let is_current =
                    matches!(flags, WEnum::Value(f) if f.contains(wl_output::Mode::Current));
                if (is_current || track.width == 0) && width > 0 && height > 0 {
                    track.width = width as u32;
                    track.height = height as u32;
                }
            }
            wl_output::Event::Name { name } if !name.is_empty() => {
                track.name = Some(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for WaylandVirtualInputState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(track) = state.outputs.get_mut(&global_name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                track.origin_x = x;
                track.origin_y = y;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                if width > 0 && height > 0 {
                    track.width = width as u32;
                    track.height = height as u32;
                }
            }
            zxdg_output_v1::Event::Name { name } if !name.is_empty() => {
                track.name = Some(name);
            }
            _ => {}
        }
    }
}

delegate_noop!(WaylandVirtualInputState: ignore wl_seat::WlSeat);
delegate_noop!(WaylandVirtualInputState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(WaylandVirtualInputState: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(WaylandVirtualInputState: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(WaylandVirtualInputState: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(WaylandVirtualInputState: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);
