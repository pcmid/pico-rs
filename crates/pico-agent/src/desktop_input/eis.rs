use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use pico_protocol::input::SCROLL_VALUE120_PER_DETENT;
use reis::ei;
use reis::event::{
    Connection as EiConnection, Device as EiDevice, DeviceCapability, EiEvent, EiEventConverter,
};
use reis::handshake::ei_handshake_blocking;

use super::types::{
    DesktopInputBackend, DesktopInputTier, DisplayTargetGeometry, PressedInputState,
    ScrollDetentAccumulator, clamp_norm_coord, map_display_norm_to_bounding_box,
};

// =============================================================================
// Tier 2A: Pure Rust `reis` EIS sender client (shared by Portal & unit tests)
// =============================================================================

/// Pure Rust `libei`/EIS sender client over a Unix stream FD.
pub struct EiInputClient {
    context: ei::Context,
    converter: EiEventConverter,
    connection: EiConnection,
    pointer_abs_devices: Vec<EiDevice>,
    pointer_rel_device: Option<EiDevice>,
    button_device: Option<EiDevice>,
    scroll_device: Option<EiDevice>,
    keyboard_device: Option<EiDevice>,
    emulating_devices: Vec<EiDevice>,
    emulation_seq: u32,
    displays: Vec<DisplayTargetGeometry>,
    pressed: PressedInputState,
    scroll_acc: ScrollDetentAccumulator,
    epoch: Instant,
}

impl EiInputClient {
    /// Complete the EIS handshake, bind Seat capabilities, and wait for devices to become resumed.
    pub fn from_stream(stream: UnixStream, client_name: &str) -> Result<Self, String> {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(1500)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));

        let context = ei::Context::new(stream)
            .map_err(|e| format!("failed to create reis::ei::Context: {e}"))?;
        let resp = ei_handshake_blocking(&context, client_name, ei::handshake::ContextType::Sender)
            .map_err(|e| format!("EIS handshake failed: {e}"))?;

        let converter = EiEventConverter::new(&context, resp);
        let connection = converter.connection().clone();

        let mut client = Self {
            context,
            converter,
            connection,
            pointer_abs_devices: Vec::new(),
            pointer_rel_device: None,
            button_device: None,
            scroll_device: None,
            keyboard_device: None,
            emulating_devices: Vec::new(),
            emulation_seq: 0,
            displays: Vec::new(),
            pressed: PressedInputState::default(),
            scroll_acc: ScrollDetentAccumulator::default(),
            epoch: Instant::now(),
        };

        client.wait_for_initial_devices(Duration::from_millis(1500))?;
        Ok(client)
    }

    fn wait_for_initial_devices(&mut self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut bound_seat = false;

        while Instant::now() < deadline {
            self.poll_incoming_once(Duration::from_millis(40))?;
            while let Some(ev) = self.converter.next_event() {
                match ev {
                    EiEvent::SeatAdded(added) => {
                        added.seat.bind_capabilities(
                            DeviceCapability::Pointer
                                | DeviceCapability::PointerAbsolute
                                | DeviceCapability::Button
                                | DeviceCapability::Scroll
                                | DeviceCapability::Keyboard,
                        );
                        bound_seat = true;
                        let _ = self.connection.flush();
                    }
                    EiEvent::DeviceAdded(added) => {
                        self.register_device(added.device);
                    }
                    EiEvent::DeviceResumed(resumed) => {
                        self.register_device(resumed.device.clone());
                        self.ensure_emulating(&resumed.device);
                    }
                    EiEvent::DevicePaused(paused) => {
                        self.stop_emulating_device(&paused.device);
                    }
                    EiEvent::DeviceRemoved(removed) => {
                        self.remove_device(&removed.device);
                    }
                    EiEvent::Disconnected(disc) => {
                        return Err(format!(
                            "EIS server disconnected during setup: {:?} ({:?})",
                            disc.reason, disc.explanation
                        ));
                    }
                    _ => {}
                }
            }
            if bound_seat && !self.emulating_devices.is_empty() {
                // Drain any remaining queued devices in a quick non-blocking pass.
                let _ = self.poll_incoming_once(Duration::from_millis(20));
                self.drain_events_nonblocking();
                break;
            }
        }

        if self.pointer_abs_devices.is_empty()
            && self.pointer_rel_device.is_none()
            && self.button_device.is_none()
            && self.keyboard_device.is_none()
        {
            return Err("EIS server advertised no usable pointer or keyboard devices".to_owned());
        }
        Ok(())
    }

    fn drain_pending_context_events(&mut self) -> Result<usize, String> {
        let mut count = 0usize;
        while let Some(res) = self.context.pending_event() {
            match res {
                reis::PendingRequestResult::Request(event) => {
                    self.converter
                        .handle_event(event)
                        .map_err(|e| format!("EIS protocol event error: {e}"))?;
                    count += 1;
                }
                reis::PendingRequestResult::ParseError(err) => {
                    return Err(format!("EIS protocol parse error: {err:?}"));
                }
                reis::PendingRequestResult::InvalidObject(id) => {
                    tracing::trace!(target: super::LOG_TARGET, object_id = id, "ignoring EIS event for unknown object");
                }
            }
        }
        Ok(count)
    }

    fn poll_incoming_once(&mut self, wait: Duration) -> Result<(), String> {
        // First drain events already buffered in `ei::Context` (for example events read in the
        // same syscall as `ei_handshake.connection`).
        if self.drain_pending_context_events()? > 0 {
            return Ok(());
        }
        let mut pfd = libc::pollfd {
            fd: self.context.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = wait.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: `&raw mut pfd` points to a valid single-element `libc::pollfd` with an open
        // socket descriptor owned by `self.context` for the duration of the `poll` call.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
        if rc <= 0 {
            return Ok(());
        }
        match self.context.read() {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(format!("EIS socket read error: {e}")),
        }
        let _ = self.drain_pending_context_events()?;
        Ok(())
    }

    fn drain_events_nonblocking(&mut self) {
        let _ = self.poll_incoming_once(Duration::from_millis(0));
        while let Some(ev) = self.converter.next_event() {
            match ev {
                EiEvent::SeatAdded(added) => {
                    added.seat.bind_capabilities(
                        DeviceCapability::Pointer
                            | DeviceCapability::PointerAbsolute
                            | DeviceCapability::Button
                            | DeviceCapability::Scroll
                            | DeviceCapability::Keyboard,
                    );
                    let _ = self.connection.flush();
                }
                EiEvent::DeviceAdded(added) => {
                    self.register_device(added.device);
                }
                EiEvent::DeviceResumed(resumed) => {
                    self.register_device(resumed.device.clone());
                    self.ensure_emulating(&resumed.device);
                }
                EiEvent::DevicePaused(paused) => {
                    self.stop_emulating_device(&paused.device);
                }
                EiEvent::DeviceRemoved(removed) => {
                    self.remove_device(&removed.device);
                }
                _ => {}
            }
        }
    }

    fn register_device(&mut self, device: EiDevice) {
        if device.has_capability(DeviceCapability::PointerAbsolute)
            && !self.pointer_abs_devices.iter().any(|d| d == &device)
        {
            self.pointer_abs_devices.push(device.clone());
        }
        if device.has_capability(DeviceCapability::Pointer) && self.pointer_rel_device.is_none() {
            self.pointer_rel_device = Some(device.clone());
        }
        if device.has_capability(DeviceCapability::Button) && self.button_device.is_none() {
            self.button_device = Some(device.clone());
        }
        if device.has_capability(DeviceCapability::Scroll) && self.scroll_device.is_none() {
            self.scroll_device = Some(device.clone());
        }
        if device.has_capability(DeviceCapability::Keyboard) && self.keyboard_device.is_none() {
            self.keyboard_device = Some(device);
        }
    }

    fn remove_device(&mut self, device: &EiDevice) {
        self.emulating_devices.retain(|d| d != device);
        self.pointer_abs_devices.retain(|d| d != device);
        if self.pointer_rel_device.as_ref() == Some(device) {
            self.pointer_rel_device = None;
        }
        if self.button_device.as_ref() == Some(device) {
            self.button_device = None;
        }
        if self.scroll_device.as_ref() == Some(device) {
            self.scroll_device = None;
        }
        if self.keyboard_device.as_ref() == Some(device) {
            self.keyboard_device = None;
        }
    }

    fn ensure_emulating(&mut self, device: &EiDevice) {
        if self.emulating_devices.iter().any(|d| d == device) {
            return;
        }
        self.emulation_seq = self.emulation_seq.wrapping_add(1);
        device
            .device()
            .start_emulating(self.connection.serial(), self.emulation_seq);
        self.emulating_devices.push(device.clone());
        let _ = self.connection.flush();
    }

    fn stop_emulating_device(&mut self, device: &EiDevice) {
        if let Some(pos) = self.emulating_devices.iter().position(|d| d == device) {
            self.emulating_devices.remove(pos);
            device.device().stop_emulating(self.connection.serial());
            let _ = self.connection.flush();
        }
    }

    fn timestamp_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    fn resolve_ei_absolute_device_and_coords(
        &self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(EiDevice, f32, f32), String> {
        let candidates: Vec<&EiDevice> = self
            .pointer_abs_devices
            .iter()
            .filter(|d| d.interface::<ei::PointerAbsolute>().is_some())
            .collect();
        if candidates.is_empty() {
            return Err("EIS PointerAbsolute device unavailable".to_owned());
        }

        let nx = f64::from(clamp_norm_coord(norm_x));
        let ny = f64::from(clamp_norm_coord(norm_y));
        let target_display = self
            .displays
            .iter()
            .find(|d| d.display_id == display_id || d.connector_name == display_id);

        let all_regions: Vec<(&EiDevice, &reis::event::Region)> = candidates
            .iter()
            .flat_map(|dev| dev.regions().iter().map(move |r| (*dev, r)))
            .collect();

        if !all_regions.is_empty() {
            let selected = all_regions
                .iter()
                .find(|(_, r)| r.mapping_id.as_deref() == Some(display_id))
                .or_else(|| {
                    target_display
                        .filter(|d| !d.connector_name.is_empty())
                        .and_then(|d| {
                            all_regions.iter().find(|(_, r)| {
                                r.mapping_id.as_deref() == Some(d.connector_name.as_str())
                            })
                        })
                })
                .or_else(|| {
                    target_display.and_then(|d| {
                        all_regions.iter().find(|(_, r)| {
                            i64::from(r.x) == i64::from(d.origin_x)
                                && i64::from(r.y) == i64::from(d.origin_y)
                                && u64::from(r.width) == u64::from(d.width)
                                && u64::from(r.height) == u64::from(d.height)
                        })
                    })
                })
                .or_else(|| {
                    target_display.and_then(|d| {
                        all_regions.iter().find(|(_, r)| {
                            i64::from(r.x) == i64::from(d.origin_x)
                                && i64::from(r.y) == i64::from(d.origin_y)
                        })
                    })
                })
                .or_else(|| {
                    self.displays
                        .iter()
                        .position(|d| d.display_id == display_id)
                        .and_then(|idx| all_regions.get(idx))
                })
                .or_else(|| {
                    display_id
                        .strip_prefix("pico_phys_")
                        .and_then(|s| s.parse::<usize>().ok())
                        .and_then(|idx| all_regions.get(idx))
                })
                .unwrap_or(&all_regions[0]);
            let (dev, region) = *selected;
            let x = f64::from(region.x) + nx * f64::from(region.width.max(1));
            let y = f64::from(region.y) + ny * f64::from(region.height.max(1));
            return Ok((dev.clone(), x as f32, y as f32));
        }

        let dev = candidates[0];
        if let Some((w, h)) = dev.dimensions() {
            let (gx, gy) =
                map_display_norm_to_bounding_box(&self.displays, display_id, norm_x, norm_y);
            return Ok((
                dev.clone(),
                (gx * f64::from(w.max(1))) as f32,
                (gy * f64::from(h.max(1))) as f32,
            ));
        }
        let target = target_display.or_else(|| self.displays.first());
        if let Some(d) = target {
            let x = f64::from(d.origin_x) + nx * f64::from(d.width.max(1));
            let y = f64::from(d.origin_y) + ny * f64::from(d.height.max(1));
            Ok((dev.clone(), x as f32, y as f32))
        } else {
            Ok((dev.clone(), (nx * 1920.0) as f32, (ny * 1080.0) as f32))
        }
    }
}

impl DesktopInputBackend for EiInputClient {
    fn tier(&self) -> DesktopInputTier {
        DesktopInputTier::PortalRemoteDesktopEis
    }

    fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
        if !displays.is_empty() {
            self.displays = displays.to_vec();
        }
    }

    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        self.drain_events_nonblocking();
        let (dev, x, y) = self.resolve_ei_absolute_device_and_coords(display_id, norm_x, norm_y)?;
        let Some(ptr_abs) = dev.interface::<ei::PointerAbsolute>() else {
            return Err("EIS device missing ei_pointer_absolute interface".to_owned());
        };
        self.ensure_emulating(&dev);
        ptr_abs.motion_absolute(x, y);
        dev.device()
            .frame(self.connection.serial(), self.timestamp_us());
        self.connection
            .flush()
            .map_err(|e| format!("EIS flush failed: {e}"))
    }

    fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        self.drain_events_nonblocking();
        let Some(dev) = self.pointer_rel_device.clone() else {
            return Err("EIS relative Pointer device unavailable".to_owned());
        };
        let Some(ptr) = dev.interface::<ei::Pointer>() else {
            return Err("EIS device missing ei_pointer interface".to_owned());
        };
        self.ensure_emulating(&dev);
        ptr.motion_relative(dx, dy);
        dev.device()
            .frame(self.connection.serial(), self.timestamp_us());
        self.connection
            .flush()
            .map_err(|e| format!("EIS flush failed: {e}"))
    }

    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        self.pressed.record_button(evdev_button, pressed);
        self.drain_events_nonblocking();
        let Some(dev) = self.button_device.clone() else {
            return Err("EIS Button device unavailable".to_owned());
        };
        let Some(btn) = dev.interface::<ei::Button>() else {
            return Err("EIS device missing ei_button interface".to_owned());
        };
        self.ensure_emulating(&dev);
        let state = if pressed {
            ei::button::ButtonState::Press
        } else {
            ei::button::ButtonState::Released
        };
        btn.button(evdev_button, state);
        dev.device()
            .frame(self.connection.serial(), self.timestamp_us());
        self.connection
            .flush()
            .map_err(|e| format!("EIS flush failed: {e}"))
    }

    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        let emit_h = dx.is_finite() && dx.abs() > f32::EPSILON;
        let emit_v = dy.is_finite() && dy.abs() > f32::EPSILON;
        if !emit_h && !emit_v {
            return Ok(());
        }
        self.drain_events_nonblocking();
        let Some(dev) = self.scroll_device.clone() else {
            return Err("EIS Scroll device unavailable".to_owned());
        };
        let Some(scroll) = dev.interface::<ei::Scroll>() else {
            return Err("EIS device missing ei_scroll interface".to_owned());
        };
        // Per libei specification, `ei_scroll.scroll_discrete` uses 120 units per logical wheel
        // click (positive Y = scroll DOWN; PICO positive Y = scroll UP). Fractional detents
        // accumulate across frames so small sub-unit ticks are never dropped.
        let v120_x = if emit_h {
            f64::from(dx) * f64::from(SCROLL_VALUE120_PER_DETENT)
        } else {
            0.0
        };
        let v120_y = if emit_v {
            -f64::from(dy) * f64::from(SCROLL_VALUE120_PER_DETENT)
        } else {
            0.0
        };
        let (disc_x, disc_y) = self.scroll_acc.take_steps(v120_x, v120_y);
        if disc_x == 0 && disc_y == 0 {
            return Ok(());
        }
        self.ensure_emulating(&dev);
        scroll.scroll_discrete(disc_x, disc_y);
        dev.device()
            .frame(self.connection.serial(), self.timestamp_us());
        self.connection
            .flush()
            .map_err(|e| format!("EIS flush failed: {e}"))
    }

    fn key(&mut self, evdev_key: u16, pressed: bool) -> Result<(), String> {
        let _ = self.pressed.record_key(evdev_key, pressed);
        self.drain_events_nonblocking();
        let Some(dev) = self.keyboard_device.clone() else {
            return Err("EIS Keyboard device unavailable".to_owned());
        };
        let Some(kbd) = dev.interface::<ei::Keyboard>() else {
            return Err("EIS device missing ei_keyboard interface".to_owned());
        };
        self.ensure_emulating(&dev);
        let state = if pressed {
            ei::keyboard::KeyState::Press
        } else {
            ei::keyboard::KeyState::Released
        };
        kbd.key(u32::from(evdev_key), state);
        dev.device()
            .frame(self.connection.serial(), self.timestamp_us());
        self.connection
            .flush()
            .map_err(|e| format!("EIS flush failed: {e}"))
    }

    fn release_all(&mut self) -> Result<(), String> {
        self.scroll_acc.reset();
        let (buttons, keys) = self.pressed.take_all_pressed();
        let serial = self.connection.serial();
        let ts = self.timestamp_us();

        if !buttons.is_empty()
            && let Some(dev) = self.button_device.clone()
            && let Some(btn) = dev.interface::<ei::Button>()
        {
            for b in buttons {
                btn.button(b, ei::button::ButtonState::Released);
            }
            dev.device().frame(serial, ts);
        }
        if !keys.is_empty()
            && let Some(dev) = self.keyboard_device.clone()
            && let Some(kbd) = dev.interface::<ei::Keyboard>()
        {
            for k in keys {
                kbd.key(u32::from(k), ei::keyboard::KeyState::Released);
            }
            dev.device().frame(serial, ts);
        }
        let _ = self.connection.flush();
        Ok(())
    }
}

impl Drop for EiInputClient {
    fn drop(&mut self) {
        let _ = self.release_all();
        let serial = self.connection.serial();
        for dev in std::mem::take(&mut self.emulating_devices) {
            dev.device().stop_emulating(serial);
        }
        let _ = self.connection.flush();
    }
}
