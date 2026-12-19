use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::time::Instant;

use wayland_client::protocol::{wl_keyboard, wl_pointer};
use wayland_client::{Connection, EventQueue};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1;

use super::keymap::{create_memfd_with_keymap, standard_us_evdev_xkb_keymap};
use super::types::{
    DesktopInputBackend, DesktopInputTier, DisplayTargetGeometry, PressedInputState,
    SCROLL_PIXELS_PER_DETENT, ScrollDetentAccumulator, VIRTUAL_ABS_EXTENT, XkbModifierState,
    clamp_norm_coord, map_display_norm_to_bounding_box, map_norm_to_u32_extent,
};
use super::wayland_state::WaylandVirtualInputState;

/// Tier 1 backend using native Wayland virtual pointer + virtual keyboard protocols.
pub struct WaylandVirtualInputBackend {
    conn: Connection,
    event_queue: EventQueue<WaylandVirtualInputState>,
    state: WaylandVirtualInputState,
    default_pointer: Option<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1>,
    output_pointers: BTreeMap<u32, zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1>,
    last_pointer_output: Option<u32>,
    /// Tracks which virtual pointer (`Some(output_global)` for v2 per-output pointer, `None`
    /// for `default_pointer`) pressed each evdev mouse button so cross-display drag releases
    /// always target the originating virtual pointer.
    button_pointer_outputs: HashMap<u32, Option<u32>>,
    virtual_keyboard: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    displays: Vec<DisplayTargetGeometry>,
    pressed: PressedInputState,
    scroll_acc: ScrollDetentAccumulator,
    last_mods: XkbModifierState,
    epoch: Instant,
}

impl WaylandVirtualInputBackend {
    /// Connect to the ambient `$WAYLAND_DISPLAY` session.
    pub fn connect_env() -> Result<Self, String> {
        let conn = Connection::connect_to_env()
            .map_err(|e| format!("failed to connect to Wayland display: {e}"))?;
        Self::from_connection(conn)
    }

    /// Connect over an explicit Unix socket (used by in-process isolated protocol tests).
    pub fn from_socket(stream: UnixStream) -> Result<Self, String> {
        let conn = Connection::from_socket(stream)
            .map_err(|e| format!("failed to create Wayland connection from socket: {e}"))?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self, String> {
        let mut event_queue = conn.new_event_queue::<WaylandVirtualInputState>();
        let qh = event_queue.handle();
        let display = conn.display();
        let _registry = display.get_registry(&qh, ());

        let mut state = WaylandVirtualInputState::new();
        event_queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland initial registry roundtrip failed: {e}"))?;

        if state.pointer_mgr.is_none() && state.keyboard_mgr.is_none() {
            return Err(
                "Wayland compositor exposes neither zwlr_virtual_pointer_manager_v1 nor zwp_virtual_keyboard_manager_v1"
                    .to_owned(),
            );
        }

        // Bind xdg_output objects for logical multi-monitor geometry if available.
        if let Some(xdg_mgr) = state.xdg_output_mgr.clone() {
            let output_keys: Vec<u32> = state.outputs.keys().copied().collect();
            for key in output_keys {
                if let Some(track) = state.outputs.get_mut(&key) {
                    let xdg = xdg_mgr.get_xdg_output(&track.output, &qh, key);
                    track.xdg_output = Some(xdg);
                }
            }
        }
        event_queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland output metadata roundtrip failed: {e}"))?;

        let default_pointer = state
            .pointer_mgr
            .as_ref()
            .map(|mgr| mgr.create_virtual_pointer(state.seat.as_ref(), &qh, ()));

        let virtual_keyboard = match (&state.keyboard_mgr, &state.seat) {
            (Some(mgr), Some(seat)) => {
                let vkbd = mgr.create_virtual_keyboard(seat, &qh, ());
                let (fd, size) = create_memfd_with_keymap(standard_us_evdev_xkb_keymap())?;
                vkbd.keymap(wl_keyboard::KeymapFormat::XkbV1 as u32, fd.as_fd(), size);
                Some(vkbd)
            }
            _ => None,
        };

        conn.flush()
            .map_err(|e| format!("Wayland virtual input initial flush failed: {e}"))?;

        let initial_displays = state.effective_displays();
        tracing::info!(
            target: super::LOG_TARGET,
            has_pointer = default_pointer.is_some(),
            pointer_version = state.pointer_mgr_version,
            has_keyboard = virtual_keyboard.is_some(),
            outputs = state.outputs.len(),
            "initialized Tier 1 Wayland virtual input backend"
        );

        Ok(Self {
            conn,
            event_queue,
            state,
            default_pointer,
            output_pointers: BTreeMap::new(),
            last_pointer_output: None,
            button_pointer_outputs: HashMap::new(),
            virtual_keyboard,
            displays: initial_displays,
            pressed: PressedInputState::default(),
            scroll_acc: ScrollDetentAccumulator::default(),
            last_mods: XkbModifierState::default(),
            epoch: Instant::now(),
        })
    }

    fn timestamp_ms(&self) -> u32 {
        self.epoch.elapsed().as_millis() as u32
    }

    fn flush_and_drain(&mut self) -> Result<(), String> {
        let _ = self.event_queue.dispatch_pending(&mut self.state);
        self.conn
            .flush()
            .map_err(|e| format!("Wayland virtual input flush failed: {e}"))
    }

    fn resolve_output_global_for_display(&self, display_id: &str) -> Option<u32> {
        if let Some(target_geom) = self
            .displays
            .iter()
            .find(|d| d.display_id == display_id || d.connector_name == display_id)
            && let Some((&global_name, _)) = self.state.outputs.iter().find(|(_, track)| {
                track.name.as_deref() == Some(target_geom.connector_name.as_str())
            })
        {
            return Some(global_name);
        }

        if let Some((&global_name, _)) = self
            .state
            .outputs
            .iter()
            .find(|(_, track)| track.name.as_deref() == Some(display_id))
        {
            return Some(global_name);
        }

        if let Some(idx) = self
            .displays
            .iter()
            .position(|d| d.display_id == display_id)
            && let Some(&global_name) = self.state.outputs.keys().nth(idx)
        {
            return Some(global_name);
        }

        if let Some(idx_str) = display_id.strip_prefix("pico_phys_")
            && let Ok(idx) = idx_str.parse::<usize>()
        {
            return self.state.outputs.keys().nth(idx).copied();
        }

        if self.state.outputs.len() == 1 {
            return self.state.outputs.keys().next().copied();
        }

        None
    }

    fn ensure_v2_output_pointer(
        &mut self,
        output_global: u32,
    ) -> Option<&zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1> {
        if self.state.pointer_mgr_version < 2 {
            return None;
        }
        if !self.output_pointers.contains_key(&output_global) {
            let mgr = self.state.pointer_mgr.as_ref()?;
            let track = self.state.outputs.get(&output_global)?;
            let qh = self.event_queue.handle();
            let ptr = mgr.create_virtual_pointer_with_output(
                self.state.seat.as_ref(),
                Some(&track.output),
                &qh,
                (),
            );
            self.output_pointers.insert(output_global, ptr);
        }
        self.output_pointers.get(&output_global)
    }

    fn pointer_for_output(
        &self,
        output: Option<u32>,
    ) -> Option<&zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1> {
        if let Some(out_global) = output
            && let Some(ptr) = self.output_pointers.get(&out_global)
        {
            return Some(ptr);
        }
        self.default_pointer.as_ref()
    }

    fn active_pointer(&self) -> Option<&zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1> {
        self.pointer_for_output(self.last_pointer_output)
    }

    fn prune_removed_output_pointers(&mut self) {
        let live_globals: BTreeSet<u32> = self.state.outputs.keys().copied().collect();
        let stale: Vec<u32> = self
            .output_pointers
            .keys()
            .copied()
            .filter(|id| !live_globals.contains(id))
            .collect();
        if stale.is_empty() {
            return;
        }
        let time = self.timestamp_ms();
        for id in stale {
            let orphaned_buttons: Vec<u32> = self
                .button_pointer_outputs
                .iter()
                .filter_map(|(&btn, &owner)| if owner == Some(id) { Some(btn) } else { None })
                .collect();
            if let Some(ptr) = self.output_pointers.remove(&id) {
                if !orphaned_buttons.is_empty() {
                    for btn in &orphaned_buttons {
                        ptr.button(time, *btn, wl_pointer::ButtonState::Released);
                        self.pressed.record_button(*btn, false);
                        self.button_pointer_outputs.remove(btn);
                    }
                    ptr.frame();
                }
                ptr.destroy();
            }
            if self.last_pointer_output == Some(id) {
                self.last_pointer_output = None;
            }
        }
        // Flush orphaned button releases and pointer destruction requests promptly so the
        // compositor receives them before the next input frame.
        let _ = self.conn.flush();
    }

    /// Synchronize hot-added or removed `wl_output` globals (e.g. dynamic virtual displays)
    /// so per-output v2 virtual pointers accurately hit newly created virtual `wl_output`s.
    fn sync_wayland_outputs(&mut self) {
        let _ = self.event_queue.dispatch_pending(&mut self.state);
        let needs_refresh = self.displays.iter().any(|d| {
            !d.connector_name.is_empty()
                && !self
                    .state
                    .outputs
                    .values()
                    .any(|o| o.name.as_deref() == Some(d.connector_name.as_str()))
        }) || self.state.outputs.len() != self.displays.len();

        if needs_refresh {
            let before_globals: BTreeSet<u32> = self.state.outputs.keys().copied().collect();
            if self.event_queue.roundtrip(&mut self.state).is_ok() {
                let qh = self.event_queue.handle();
                let mut bound_new_xdg = false;
                if let Some(xdg_mgr) = self.state.xdg_output_mgr.clone() {
                    for (&key, track) in &mut self.state.outputs {
                        if track.xdg_output.is_none() {
                            track.xdg_output =
                                Some(xdg_mgr.get_xdg_output(&track.output, &qh, key));
                            bound_new_xdg = true;
                        }
                    }
                }
                let added_any = self
                    .state
                    .outputs
                    .keys()
                    .any(|k| !before_globals.contains(k));
                if added_any || bound_new_xdg {
                    let _ = self.event_queue.roundtrip(&mut self.state);
                }
            }
        }
        self.prune_removed_output_pointers();
    }
}

impl DesktopInputBackend for WaylandVirtualInputBackend {
    fn tier(&self) -> DesktopInputTier {
        DesktopInputTier::WaylandVirtualInput
    }

    fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
        if !displays.is_empty() {
            self.displays = displays.to_vec();
        }
        self.sync_wayland_outputs();
    }

    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        let time = self.timestamp_ms();
        let nx = clamp_norm_coord(norm_x);
        let ny = clamp_norm_coord(norm_y);

        if self.state.pointer_mgr_version >= 2
            && let Some(output_global) = self.resolve_output_global_for_display(display_id)
            && let Some(ptr) = self.ensure_v2_output_pointer(output_global)
        {
            let x = map_norm_to_u32_extent(nx, VIRTUAL_ABS_EXTENT);
            let y = map_norm_to_u32_extent(ny, VIRTUAL_ABS_EXTENT);
            ptr.motion_absolute(time, x, y, VIRTUAL_ABS_EXTENT, VIRTUAL_ABS_EXTENT);
            ptr.frame();
            self.last_pointer_output = Some(output_global);
            return self.flush_and_drain();
        }

        let Some(ptr) = self.default_pointer.as_ref() else {
            return Err("Wayland virtual pointer unavailable".to_owned());
        };
        let geom_list = if self.displays.is_empty() {
            self.state.effective_displays()
        } else {
            self.displays.clone()
        };
        let (gx, gy) = map_display_norm_to_bounding_box(&geom_list, display_id, nx, ny);
        let x = map_norm_to_u32_extent(gx as f32, VIRTUAL_ABS_EXTENT);
        let y = map_norm_to_u32_extent(gy as f32, VIRTUAL_ABS_EXTENT);
        ptr.motion_absolute(time, x, y, VIRTUAL_ABS_EXTENT, VIRTUAL_ABS_EXTENT);
        ptr.frame();
        self.last_pointer_output = None;
        self.flush_and_drain()
    }

    fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        let Some(ptr) = self.active_pointer() else {
            return Err("Wayland virtual pointer unavailable".to_owned());
        };
        let time = self.timestamp_ms();
        ptr.motion(time, f64::from(dx), f64::from(dy));
        ptr.frame();
        self.flush_and_drain()
    }

    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        let already_pressed = self.pressed.is_button_pressed(evdev_button);
        if pressed == already_pressed {
            // Idempotently ignore duplicate presses or orphan releases (e.g. a button that was
            // already released when its originating hot-unplugged output pointer was pruned).
            return Ok(());
        }

        let time = self.timestamp_ms();
        let target_output = if pressed {
            self.last_pointer_output
                .filter(|id| self.output_pointers.contains_key(id))
        } else {
            self.button_pointer_outputs
                .remove(&evdev_button)
                .unwrap_or(self.last_pointer_output)
        };
        let Some(ptr) = self.pointer_for_output(target_output).cloned() else {
            return Err("Wayland virtual pointer unavailable".to_owned());
        };
        self.pressed.record_button(evdev_button, pressed);
        if pressed {
            self.button_pointer_outputs
                .insert(evdev_button, target_output);
        }
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        ptr.button(time, evdev_button, state);
        ptr.frame();
        self.flush_and_drain()
    }

    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        let emit_v = dy.is_finite() && dy.abs() > f32::EPSILON;
        let emit_h = dx.is_finite() && dx.abs() > f32::EPSILON;
        if !emit_v && !emit_h {
            return Ok(());
        }
        let Some(ptr) = self.active_pointer().cloned() else {
            return Err("Wayland virtual pointer unavailable".to_owned());
        };
        let time = self.timestamp_ms();
        // Wayland vertical axis positive = scroll DOWN; PICO positive = scroll UP.
        let (discrete_x, discrete_y) = self.scroll_acc.take_steps(
            if emit_h { f64::from(dx) } else { 0.0 },
            if emit_v { -f64::from(dy) } else { 0.0 },
        );
        ptr.axis_source(wl_pointer::AxisSource::Wheel);

        if emit_v {
            let wl_val = -f64::from(dy) * SCROLL_PIXELS_PER_DETENT;
            if discrete_y != 0 {
                ptr.axis_discrete(time, wl_pointer::Axis::VerticalScroll, wl_val, discrete_y);
            } else {
                ptr.axis(time, wl_pointer::Axis::VerticalScroll, wl_val);
            }
        }
        if emit_h {
            let wl_val = f64::from(dx) * SCROLL_PIXELS_PER_DETENT;
            if discrete_x != 0 {
                ptr.axis_discrete(time, wl_pointer::Axis::HorizontalScroll, wl_val, discrete_x);
            } else {
                ptr.axis(time, wl_pointer::Axis::HorizontalScroll, wl_val);
            }
        }

        ptr.frame();
        self.flush_and_drain()
    }

    fn key(&mut self, evdev_key: u16, pressed: bool) -> Result<(), String> {
        let mods = self.pressed.record_key(evdev_key, pressed);
        let Some(vkbd) = self.virtual_keyboard.as_ref() else {
            return Err("Wayland virtual keyboard unavailable".to_owned());
        };
        let time = self.timestamp_ms();
        let state = if pressed { 1u32 } else { 0u32 };
        vkbd.key(time, u32::from(evdev_key), state);
        if mods != self.last_mods {
            vkbd.modifiers(mods.depressed, mods.latched, mods.locked, mods.group);
            self.last_mods = mods;
        }
        self.flush_and_drain()
    }

    fn release_all(&mut self) -> Result<(), String> {
        self.scroll_acc.reset();
        let (buttons, keys) = self.pressed.take_all_pressed();
        let mut button_owners = std::mem::take(&mut self.button_pointer_outputs);
        if buttons.is_empty() && keys.is_empty() && self.last_mods.depressed == 0 {
            return Ok(());
        }
        let time = self.timestamp_ms();
        if !buttons.is_empty() {
            let mut grouped: BTreeMap<Option<u32>, Vec<u32>> = BTreeMap::new();
            for btn in buttons {
                let owner = button_owners
                    .remove(&btn)
                    .unwrap_or(self.last_pointer_output);
                grouped.entry(owner).or_default().push(btn);
            }
            for (owner, group_btns) in grouped {
                if let Some(ptr) = self.pointer_for_output(owner) {
                    for btn in group_btns {
                        ptr.button(time, btn, wl_pointer::ButtonState::Released);
                    }
                    ptr.frame();
                }
            }
        }
        if (!keys.is_empty() || self.last_mods.depressed != 0)
            && let Some(vkbd) = self.virtual_keyboard.as_ref()
        {
            for k in keys {
                vkbd.key(time, u32::from(k), 0);
            }
            let cleared_mods = self.pressed.modifier_state();
            if cleared_mods != self.last_mods {
                vkbd.modifiers(
                    cleared_mods.depressed,
                    cleared_mods.latched,
                    cleared_mods.locked,
                    cleared_mods.group,
                );
                self.last_mods = cleared_mods;
            }
        }
        self.flush_and_drain()
    }
}

impl Drop for WaylandVirtualInputBackend {
    fn drop(&mut self) {
        let _ = self.release_all();
        for (_, ptr) in std::mem::take(&mut self.output_pointers) {
            ptr.destroy();
        }
        if let Some(ptr) = self.default_pointer.take() {
            ptr.destroy();
        }
        if let Some(vkbd) = self.virtual_keyboard.take() {
            vkbd.destroy();
        }
        let _ = self.conn.flush();
    }
}
