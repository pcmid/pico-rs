use std::fs;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use pico_agent::capabilities::{encode_wl_message, encode_wl_string};
use pico_agent::desktop_input::{
    DesktopInputBackend, DesktopInputTier, DisplayTargetGeometry, EiInputClient, PressedInputState,
    UI_ABS_SETUP, UI_DEV_SETUP, UinputAbsSetup, UinputSetup, WaylandVirtualInputBackend,
    XKB_MOD_CONTROL, XKB_MOD_LOCK, XKB_MOD_MOD1, XKB_MOD_MOD2, XKB_MOD_MOD4, XKB_MOD_SHIFT,
    map_display_norm_to_bounding_box, map_norm_to_u32_extent, standard_us_evdev_xkb_keymap,
};
use pico_protocol::input::evdev::{
    BTN_LEFT, KEY_A, KEY_CAPSLOCK, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTMETA, KEY_LEFTSHIFT,
    KEY_NUMLOCK,
};
use reis::{PendingRequestResult, eis, handshake::EisHandshaker};

use crate::common_helpers::*;

#[test]
fn wayland_virtual_input_in_memory_roundtrip_pointer_keyboard_and_anti_stuck_release() {
    let (client_sock, mut server_sock) = UnixStream::pair().expect("UnixStream::pair");
    let _ = server_sock.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = server_sock.set_write_timeout(Some(Duration::from_secs(3)));

    let recorded = Arc::new(Mutex::new(RecordedWaylandInputOps::default()));
    let rec_srv = Arc::clone(&recorded);

    let server_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut fds = Vec::<OwnedFd>::new();
        let mut registry_id = 0u32;
        let mut ptr_mgr_id = 0u32;
        let mut kbd_mgr_id = 0u32;

        loop {
            if !recv_wl_chunk_with_fds(&server_sock, &mut buf, &mut fds) {
                break;
            }
            let mut cursor = 0usize;
            let mut reply = Vec::new();
            while buf.len() - cursor >= 8 {
                let obj = read_wl_u32(&buf, cursor);
                let word = read_wl_u32(&buf, cursor + 4);
                let op = (word & 0xffff) as u16;
                let sz = (word >> 16) as usize;
                if sz < 8 || buf.len() - cursor < sz {
                    break;
                }
                let body = &buf[cursor + 8..cursor + sz];
                cursor += sz;

                if obj == 1 {
                    match op {
                        // wl_display::sync(callback)
                        0 => {
                            let cb_id = read_wl_u32(body, 0);
                            encode_wl_message(&mut reply, cb_id, 0, &0u32.to_ne_bytes());
                            // wl_display::delete_id(cb_id)
                            encode_wl_message(&mut reply, 1, 1, &cb_id.to_ne_bytes());
                        }
                        // wl_display::get_registry(registry)
                        1 => {
                            registry_id = read_wl_u32(body, 0);
                            for (name, iface, ver) in [
                                (1u32, "wl_seat", 5u32),
                                (2u32, "wl_output", 4u32),
                                (3u32, "zwlr_virtual_pointer_manager_v1", 2u32),
                                (4u32, "zwp_virtual_keyboard_manager_v1", 1u32),
                            ] {
                                let mut g = Vec::new();
                                g.extend_from_slice(&name.to_ne_bytes());
                                encode_wl_string(&mut g, iface);
                                g.extend_from_slice(&ver.to_ne_bytes());
                                encode_wl_message(&mut reply, registry_id, 0, &g);
                            }
                        }
                        _ => {}
                    }
                } else if obj == registry_id && op == 0 {
                    // wl_registry::bind(name, iface_str, version, new_id)
                    let name = read_wl_u32(body, 0);
                    let str_len = read_wl_u32(body, 4) as usize;
                    let padded = (str_len + 3) & !3;
                    let new_id = read_wl_u32(body, 8 + padded + 4);
                    match name {
                        2 => {
                            let output_id = new_id;
                            // Send wl_output::name("DP-2") [op=4], mode(Current, 2560, 1440, 60000) [op=1], done [op=2]
                            let mut n_body = Vec::new();
                            encode_wl_string(&mut n_body, "DP-2");
                            encode_wl_message(&mut reply, output_id, 4, &n_body);
                            let mut m_body = Vec::new();
                            m_body.extend_from_slice(&1u32.to_ne_bytes());
                            m_body.extend_from_slice(&2560i32.to_ne_bytes());
                            m_body.extend_from_slice(&1440i32.to_ne_bytes());
                            m_body.extend_from_slice(&60000i32.to_ne_bytes());
                            encode_wl_message(&mut reply, output_id, 1, &m_body);
                            encode_wl_message(&mut reply, output_id, 2, &[]);
                        }
                        3 => ptr_mgr_id = new_id,
                        4 => kbd_mgr_id = new_id,
                        _ => {}
                    }
                } else if obj == ptr_mgr_id {
                    let mut guard = rec_srv.lock().unwrap();
                    match op {
                        // create_virtual_pointer(seat, id)
                        0 => guard.created_default_ptr_id = Some(read_wl_u32(body, 4)),
                        // create_virtual_pointer_with_output(seat, output, id)
                        2 => guard.created_output_ptr_id = Some(read_wl_u32(body, 8)),
                        _ => {}
                    }
                } else if obj == kbd_mgr_id && op == 0 {
                    // create_virtual_keyboard(seat, id)
                    rec_srv.lock().unwrap().created_vkbd_id = Some(read_wl_u32(body, 4));
                } else {
                    let mut guard = rec_srv.lock().unwrap();
                    if guard.created_default_ptr_id == Some(obj)
                        || guard.created_output_ptr_id == Some(obj)
                    {
                        match op {
                            // motion_absolute(time, x, y, x_extent, y_extent)
                            1 => guard.motion_abs.push((
                                obj,
                                read_wl_u32(body, 4),
                                read_wl_u32(body, 8),
                                read_wl_u32(body, 12),
                                read_wl_u32(body, 16),
                            )),
                            // button(time, button, state)
                            2 => guard.buttons.push((
                                obj,
                                read_wl_u32(body, 4),
                                read_wl_u32(body, 8),
                            )),
                            // axis(time, axis, value)
                            3 => guard.axis_events.push((
                                read_wl_u32(body, 4),
                                read_wl_fixed(body, 8),
                                None,
                            )),
                            // frame()
                            4 => guard.frames += 1,
                            // axis_source(source)
                            5 => guard.axis_sources.push(read_wl_u32(body, 0)),
                            // axis_discrete(time, axis, value, discrete)
                            7 => guard.axis_events.push((
                                read_wl_u32(body, 4),
                                read_wl_fixed(body, 8),
                                Some(read_wl_i32(body, 12)),
                            )),
                            _ => {}
                        }
                    } else if guard.created_vkbd_id == Some(obj) {
                        match op {
                            // keymap(format, size) + 1 FD
                            0 => {
                                let size = read_wl_u32(body, 4) as usize;
                                if !fds.is_empty() {
                                    let fd = fds.remove(0);
                                    let mut file = fs::File::from(fd);
                                    let mut text = vec![0u8; size];
                                    if file.read_exact(&mut text).is_ok() {
                                        if text.last() == Some(&0) {
                                            text.pop();
                                        }
                                        guard.keymap_text =
                                            Some(String::from_utf8_lossy(&text).into_owned());
                                    }
                                }
                            }
                            // key(time, key, state)
                            1 => guard
                                .keys
                                .push((read_wl_u32(body, 4), read_wl_u32(body, 8))),
                            // modifiers(depressed, latched, locked, group)
                            2 => guard.modifiers.push((
                                read_wl_u32(body, 0),
                                read_wl_u32(body, 4),
                                read_wl_u32(body, 8),
                                read_wl_u32(body, 12),
                            )),
                            _ => {}
                        }
                    }
                }
            }
            if cursor > 0 {
                buf.drain(0..cursor);
            }
            if !reply.is_empty() && server_sock.write_all(&reply).is_err() {
                break;
            }
        }
    });

    {
        let mut backend =
            WaylandVirtualInputBackend::from_socket(client_sock).expect("connect to mock Wayland");
        assert_eq!(backend.tier(), DesktopInputTier::WaylandVirtualInput);

        // 1) Absolute motion bound to v2 wl_output "DP-2"
        backend.motion_absolute("DP-2", 0.5, 0.25).unwrap();
        // 2) Left mouse button press (left held on purpose to verify release_all!)
        backend.pointer_button(BTN_LEFT, true).unwrap();
        // 3) Scroll: dx=+1.0 (right), dy=+2.0 (PICO UP -> Wayland vertical MUST be negative!)
        backend.pointer_scroll(1.0, 2.0).unwrap();
        // 4) Keyboard Shift + A pressed (held on purpose to verify anti-stuck release!)
        backend.key(KEY_LEFTSHIFT, true).unwrap();
        backend.key(KEY_A, true).unwrap();
        // 5) Trigger anti-stuck-key cleanup
        backend.release_all().unwrap();
    }

    server_thread.join().unwrap();

    let rec = recorded.lock().unwrap();
    assert!(
        rec.created_output_ptr_id.is_some(),
        "v2 manager must create output-bound pointer"
    );
    let out_ptr = rec.created_output_ptr_id.unwrap();
    assert!(
        rec.motion_abs
            .iter()
            .any(|&(obj, x, y, ex, ey)| obj == out_ptr
                && (x as i32 - 32768).abs() <= 1
                && (y as i32 - 16384).abs() <= 1
                && ex == 65535
                && ey == 65535),
        "unexpected motion_abs events: {:?}",
        rec.motion_abs
    );

    // Button press + automatic release on release_all()
    assert!(rec.buttons.contains(&(out_ptr, BTN_LEFT, 1)));
    assert!(rec.buttons.contains(&(out_ptr, BTN_LEFT, 0)));

    // Scroll axis_source(Wheel=0), vertical negated (-30.0, discrete=-2), horizontal (+15.0, discrete=+1)
    assert!(rec.axis_sources.contains(&0));
    assert!(
        rec.axis_events
            .iter()
            .any(|&(axis, val, disc)| axis == 0 && (val + 30.0).abs() < 0.2 && disc == Some(-2)),
        "expected vertical scroll down=-30.0, got {:?}",
        rec.axis_events
    );
    assert!(
        rec.axis_events
            .iter()
            .any(|&(axis, val, disc)| axis == 1 && (val - 15.0).abs() < 0.2 && disc == Some(1)),
        "expected horizontal scroll=+15.0, got {:?}",
        rec.axis_events
    );
    assert!(rec.frames >= 4);

    // XKB keymap memfd verified
    let km = rec
        .keymap_text
        .as_deref()
        .expect("server must receive XKB keymap over memfd");
    assert!(km.starts_with("xkb_keymap {"));
    assert!(km.contains("<AC01> = 38;"));
    assert!(km.contains("modifier_map Shift"));

    // Keyboard presses, modifier update, and automatic release_all cleanup
    assert!(rec.keys.contains(&(u32::from(KEY_LEFTSHIFT), 1)));
    assert!(rec.keys.contains(&(u32::from(KEY_A), 1)));
    assert!(rec.keys.contains(&(u32::from(KEY_A), 0)));
    assert!(rec.keys.contains(&(u32::from(KEY_LEFTSHIFT), 0)));
    assert!(rec.modifiers.contains(&(XKB_MOD_SHIFT, 0, 0, 0)));
    assert!(rec.modifiers.contains(&(0, 0, 0, 0)));
}

// =============================================================================
// 3. In-memory `reis::eis` <-> `EiInputClient` protocol negotiation & injection test
// =============================================================================

#[derive(Debug, Default)]
struct RecordedEisOps {
    start_emulating_count: usize,
    stop_emulating_count: usize,
    motion_abs: Vec<(f32, f32)>,
    buttons: Vec<(u32, eis::button::ButtonState)>,
    scroll_discretes: Vec<(i32, i32)>,
    keys: Vec<(u32, eis::keyboard::KeyState)>,
    frames: usize,
}

#[test]
fn eis_in_memory_roundtrip_handshake_bind_inject_and_release_all() {
    let (client_sock, server_sock) = UnixStream::pair().expect("UnixStream::pair");
    let recorded = Arc::new(Mutex::new(RecordedEisOps::default()));
    let rec_srv = Arc::clone(&recorded);

    let srv_thread = thread::spawn(move || {
        let ctx = eis::Context::new(server_sock).expect("eis::Context::new");
        let mut handshaker = EisHandshaker::new(&ctx, 1);
        let mut resp = None;
        let deadline = Instant::now() + Duration::from_secs(3);

        while resp.is_none() && Instant::now() < deadline {
            match ctx.read() {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => return,
            }
            while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                if let Ok(Some(r)) = handshaker.handle_request(req) {
                    resp = Some(r);
                    break;
                }
            }
        }
        let Some(resp) = resp else {
            return;
        };

        // Advertise a seat with PointerAbsolute + Pointer + Button + Scroll + Keyboard
        let seat = resp.connection.seat(1);
        seat.name("pico-test-seat");
        seat.capability(1 << 0, "ei_pointer");
        seat.capability(1 << 1, "ei_pointer_absolute");
        seat.capability(1 << 2, "ei_button");
        seat.capability(1 << 3, "ei_scroll");
        seat.capability(1 << 4, "ei_keyboard");
        seat.done();
        let _ = ctx.flush();

        let mut device_sent = false;
        let mut serial = 2u32;
        let mut _held_objects: Vec<Box<dyn std::any::Any>> = Vec::new();

        while Instant::now() < deadline {
            match ctx.read() {
                Ok(0) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            }
            while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                match req {
                    eis::Request::Seat(_, eis::seat::Request::Bind { .. }) if !device_sent => {
                        device_sent = true;
                        let dev = seat.device(1);
                        dev.name("pico-virtual-combo");
                        dev.device_type(eis::device::DeviceType::Virtual);
                        dev.region_mapping_id("pico_phys_0");
                        dev.region(0, 0, 2560, 1440, 1.0);
                        let p_rel: eis::Pointer = dev.interface(1);
                        let p_abs: eis::PointerAbsolute = dev.interface(1);
                        let btn: eis::Button = dev.interface(1);
                        let scroll: eis::Scroll = dev.interface(1);
                        let kbd: eis::Keyboard = dev.interface(1);
                        dev.done();
                        dev.resumed(serial);
                        serial += 1;
                        let _ = ctx.flush();
                        _held_objects.push(Box::new((dev, p_rel, p_abs, btn, scroll, kbd)));
                    }
                    eis::Request::Device(_, eis::device::Request::StartEmulating { .. }) => {
                        rec_srv.lock().unwrap().start_emulating_count += 1;
                    }
                    eis::Request::Device(_, eis::device::Request::StopEmulating { .. }) => {
                        rec_srv.lock().unwrap().stop_emulating_count += 1;
                    }
                    eis::Request::Device(_, eis::device::Request::Frame { .. }) => {
                        rec_srv.lock().unwrap().frames += 1;
                    }
                    eis::Request::PointerAbsolute(
                        _,
                        eis::pointer_absolute::Request::MotionAbsolute { x, y },
                    ) => {
                        rec_srv.lock().unwrap().motion_abs.push((x, y));
                    }
                    eis::Request::Button(_, eis::button::Request::Button { button, state }) => {
                        rec_srv.lock().unwrap().buttons.push((button, state));
                    }
                    eis::Request::Scroll(_, eis::scroll::Request::ScrollDiscrete { x, y }) => {
                        rec_srv.lock().unwrap().scroll_discretes.push((x, y));
                    }
                    eis::Request::Keyboard(_, eis::keyboard::Request::Key { key, state }) => {
                        rec_srv.lock().unwrap().keys.push((key, state));
                    }
                    _ => {}
                }
            }
        }
    });

    {
        let mut client =
            EiInputClient::from_stream(client_sock, "pico-test-client").expect("EIS client setup");
        assert_eq!(client.tier(), DesktopInputTier::PortalRemoteDesktopEis);

        client.motion_absolute("pico_phys_0", 0.5, 0.5).unwrap();
        client.pointer_button(BTN_LEFT, true).unwrap();
        client.pointer_scroll(0.0, 1.0).unwrap();
        client.key(KEY_A, true).unwrap();
        // Release stuck button & key automatically
        client.release_all().unwrap();
    }

    srv_thread.join().unwrap();

    let rec = recorded.lock().unwrap();
    assert!(rec.start_emulating_count >= 1);
    assert!(rec.stop_emulating_count >= 1);
    assert!(
        rec.motion_abs
            .iter()
            .any(|&(x, y)| (x - 1280.0).abs() < 1.0 && (y - 720.0).abs() < 1.0),
        "unexpected EIS motion_abs: {:?}",
        rec.motion_abs
    );
    assert!(
        rec.buttons
            .contains(&(BTN_LEFT, eis::button::ButtonState::Press))
    );
    assert!(
        rec.buttons
            .contains(&(BTN_LEFT, eis::button::ButtonState::Released))
    );
    assert!(
        rec.scroll_discretes.contains(&(0, -120)),
        "expected EIS scroll_discrete (0, -120), got {:?}",
        rec.scroll_discretes
    );
    assert!(
        rec.keys
            .contains(&(u32::from(KEY_A), eis::keyboard::KeyState::Press))
    );
    assert!(
        rec.keys
            .contains(&(u32::from(KEY_A), eis::keyboard::KeyState::Released))
    );
    assert!(rec.frames >= 5);
}

// =============================================================================
// 4. Multi-monitor coordinate mapping, modifiers, XKB keymap, and uinput ABI layout
// =============================================================================

#[test]
fn multimonitor_coord_mapping_modifier_state_and_uinput_abi_layout() {
    let displays = vec![
        DisplayTargetGeometry {
            display_id: "pico_phys_0".to_owned(),
            connector_name: "DP-1".to_owned(),
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        },
        DisplayTargetGeometry {
            display_id: "pico_phys_1".to_owned(),
            connector_name: "DP-2".to_owned(),
            origin_x: 1920,
            origin_y: 0,
            width: 1920,
            height: 1080,
        },
    ];

    // Center of left monitor -> x = 0.25 of combined width, y = 0.5
    let (gx0, gy0) = map_display_norm_to_bounding_box(&displays, "pico_phys_0", 0.5, 0.5);
    assert!((gx0 - 0.25).abs() < 1e-4);
    assert!((gy0 - 0.5).abs() < 1e-4);

    // Center of right monitor (matched by connector name) -> x = 0.75, y = 0.5
    let (gx1, gy1) = map_display_norm_to_bounding_box(&displays, "DP-2", 0.5, 0.5);
    assert!((gx1 - 0.75).abs() < 1e-4);
    assert!((gy1 - 0.5).abs() < 1e-4);

    // Out-of-range & NaN clamping
    assert_eq!(map_norm_to_u32_extent(-0.5, 65535), 0);
    assert_eq!(map_norm_to_u32_extent(1.8, 65535), 65535);
    assert_eq!(map_norm_to_u32_extent(f32::NAN, 65535), 0);

    // Modifier state machine
    let mut pressed = PressedInputState::default();
    assert_eq!(
        pressed.record_key(KEY_LEFTSHIFT, true).depressed,
        XKB_MOD_SHIFT
    );
    assert_eq!(
        pressed.record_key(KEY_LEFTCTRL, true).depressed,
        XKB_MOD_SHIFT | XKB_MOD_CONTROL
    );
    assert_eq!(
        pressed.record_key(KEY_LEFTALT, true).depressed,
        XKB_MOD_SHIFT | XKB_MOD_CONTROL | XKB_MOD_MOD1
    );
    assert_eq!(
        pressed.record_key(KEY_LEFTMETA, true).depressed,
        XKB_MOD_SHIFT | XKB_MOD_CONTROL | XKB_MOD_MOD1 | XKB_MOD_MOD4
    );
    assert_eq!(pressed.record_key(KEY_CAPSLOCK, true).locked, XKB_MOD_LOCK);
    assert_eq!(pressed.record_key(KEY_CAPSLOCK, false).locked, XKB_MOD_LOCK);
    assert_eq!(
        pressed.record_key(KEY_NUMLOCK, true).locked,
        XKB_MOD_LOCK | XKB_MOD_MOD2
    );
    let (btns, keys) = pressed.take_all_pressed();
    assert!(btns.is_empty());
    assert_eq!(keys.len(), 5);
    assert_eq!(pressed.modifier_state().depressed, 0);

    // Standard XKB keymap sanity check
    let keymap = standard_us_evdev_xkb_keymap();
    assert!(keymap.contains("xkb_keycodes"));
    assert!(keymap.contains("xkb_types"));
    assert!(keymap.contains("xkb_compatibility"));
    assert!(keymap.contains("xkb_symbols"));

    // Linux <linux/uinput.h> exact ABI struct sizes and ioctl numbers (read-only compile-time check)
    assert_eq!(std::mem::size_of::<UinputSetup>(), 92);
    assert_eq!(std::mem::size_of::<UinputAbsSetup>(), 28);
    assert_eq!(UI_DEV_SETUP, 0x405c_5503);
    assert_eq!(UI_ABS_SETUP, 0x401c_5504);
}
