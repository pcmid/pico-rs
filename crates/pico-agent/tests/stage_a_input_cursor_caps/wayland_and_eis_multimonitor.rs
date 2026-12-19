use std::collections::HashMap;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use pico_agent::capabilities::{encode_wl_message, encode_wl_string};
use pico_agent::desktop_input::{
    DesktopInputBackend, DisplayTargetGeometry, EiInputClient, WaylandVirtualInputBackend,
};
use pico_protocol::input::evdev::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
use reis::{PendingRequestResult, eis, handshake::EisHandshaker};

use crate::common_helpers::*;

#[test]
fn wayland_v2_cross_display_drag_releases_origin_pointer_and_zero_scroll_skips_axis_source() {
    let (client_sock, mut server_sock) = UnixStream::pair().expect("UnixStream::pair");
    #[derive(Default)]
    struct DualWlRec {
        output_ptrs: HashMap<u32, u32>, // ptr_obj_id -> output_obj_id
        output_names: HashMap<u32, String>,
        buttons: Vec<(u32, u32, u32)>, // (ptr_obj_id, button, state)
        frames: Vec<u32>,              // ptr_obj_id
        axis_sources: Vec<u32>,
    }
    let recorded = Arc::new(Mutex::new(DualWlRec::default()));
    let rec_bg = Arc::clone(&recorded);

    let srv = thread::spawn(move || {
        let _ = server_sock.set_read_timeout(Some(Duration::from_millis(50)));
        let mut buf = Vec::new();
        let mut fds = Vec::new();
        let mut registry_id = 0u32;
        let mut ptr_mgr_id = 0u32;
        let mut xdg_mgr_id = 0u32;
        let mut output_obj_names: HashMap<u32, (String, i32, i32, i32, i32)> = HashMap::new();
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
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
                    if op == 0 {
                        let cb = read_wl_u32(body, 0);
                        encode_wl_message(&mut reply, cb, 0, &0u32.to_ne_bytes());
                        encode_wl_message(&mut reply, 1, 1, &cb.to_ne_bytes());
                    } else if op == 1 {
                        registry_id = read_wl_u32(body, 0);
                        for (name, iface, ver) in [
                            (1u32, "wl_seat", 7u32),
                            (2, "zwlr_virtual_pointer_manager_v1", 2),
                            (3, "zxdg_output_manager_v1", 3),
                            (10, "wl_output", 4),
                            (11, "wl_output", 4),
                        ] {
                            let mut g = Vec::new();
                            g.extend_from_slice(&name.to_ne_bytes());
                            encode_wl_string(&mut g, iface);
                            g.extend_from_slice(&ver.to_ne_bytes());
                            encode_wl_message(&mut reply, registry_id, 0, &g);
                        }
                    }
                } else if obj == registry_id && op == 0 {
                    let name = read_wl_u32(body, 0);
                    let slen = read_wl_u32(body, 4) as usize;
                    let padded = (slen + 3) & !3;
                    let new_id = read_wl_u32(body, 8 + padded + 4);
                    match name {
                        2 => ptr_mgr_id = new_id,
                        3 => xdg_mgr_id = new_id,
                        10 => {
                            output_obj_names.insert(new_id, ("DP-1".to_owned(), 0, 0, 1920, 1080));
                            rec_bg
                                .lock()
                                .unwrap()
                                .output_names
                                .insert(new_id, "DP-1".to_owned());
                            let mut nb = Vec::new();
                            encode_wl_string(&mut nb, "DP-1");
                            encode_wl_message(&mut reply, new_id, 4, &nb);
                            encode_wl_message(&mut reply, new_id, 2, &[]);
                        }
                        11 => {
                            output_obj_names
                                .insert(new_id, ("DP-2".to_owned(), 1920, 0, 2560, 1440));
                            rec_bg
                                .lock()
                                .unwrap()
                                .output_names
                                .insert(new_id, "DP-2".to_owned());
                            let mut nb = Vec::new();
                            encode_wl_string(&mut nb, "DP-2");
                            encode_wl_message(&mut reply, new_id, 4, &nb);
                            encode_wl_message(&mut reply, new_id, 2, &[]);
                        }
                        _ => {}
                    }
                } else if obj == xdg_mgr_id && op == 1 {
                    let xdg_id = read_wl_u32(body, 0);
                    let out_id = read_wl_u32(body, 4);
                    if let Some((name, x, y, w, h)) = output_obj_names.get(&out_id) {
                        let mut pos = Vec::new();
                        pos.extend_from_slice(&x.to_ne_bytes());
                        pos.extend_from_slice(&y.to_ne_bytes());
                        encode_wl_message(&mut reply, xdg_id, 0, &pos);
                        let mut szb = Vec::new();
                        szb.extend_from_slice(&w.to_ne_bytes());
                        szb.extend_from_slice(&h.to_ne_bytes());
                        encode_wl_message(&mut reply, xdg_id, 1, &szb);
                        let mut nb = Vec::new();
                        encode_wl_string(&mut nb, name);
                        encode_wl_message(&mut reply, xdg_id, 3, &nb);
                        encode_wl_message(&mut reply, xdg_id, 2, &[]);
                    }
                } else if obj == ptr_mgr_id && op == 2 {
                    // create_virtual_pointer_with_output(seat, output, id)
                    let out_id = read_wl_u32(body, 4);
                    let ptr_id = read_wl_u32(body, 8);
                    rec_bg.lock().unwrap().output_ptrs.insert(ptr_id, out_id);
                } else {
                    let mut g = rec_bg.lock().unwrap();
                    if g.output_ptrs.contains_key(&obj) {
                        match op {
                            2 => g
                                .buttons
                                .push((obj, read_wl_u32(body, 4), read_wl_u32(body, 8))),
                            4 => g.frames.push(obj),
                            5 => g.axis_sources.push(read_wl_u32(body, 0)),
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
        let mut backend = WaylandVirtualInputBackend::from_socket(client_sock).unwrap();
        // Press BTN_LEFT on DP-1, drag onto DP-2, release BTN_LEFT -> MUST release on DP-1 pointer!
        backend.motion_absolute("DP-1", 0.5, 0.5).unwrap();
        backend.pointer_button(BTN_LEFT, true).unwrap();
        backend.motion_absolute("DP-2", 0.5, 0.5).unwrap();
        backend.pointer_button(BTN_LEFT, false).unwrap();

        // Press BTN_RIGHT on DP-1, move to DP-2, call release_all() -> MUST release on DP-1 pointer!
        backend.motion_absolute("DP-1", 0.25, 0.25).unwrap();
        backend.pointer_button(BTN_RIGHT, true).unwrap();
        backend.motion_absolute("DP-2", 0.75, 0.75).unwrap();
        backend.release_all().unwrap();

        // Zero / non-finite scrolls must NOT emit axis_source.
        backend.pointer_scroll(0.0, 0.0).unwrap();
        backend.pointer_scroll(f32::NAN, f32::INFINITY).unwrap();
    }
    srv.join().unwrap();

    let rec = recorded.lock().unwrap();
    let dp1_ptr = *rec
        .output_ptrs
        .iter()
        .find(|&(_, out_id)| rec.output_names.get(out_id).map(String::as_str) == Some("DP-1"))
        .expect("DP-1 pointer created")
        .0;
    let dp2_ptr = *rec
        .output_ptrs
        .iter()
        .find(|&(_, out_id)| rec.output_names.get(out_id).map(String::as_str) == Some("DP-2"))
        .expect("DP-2 pointer created")
        .0;

    assert!(
        rec.buttons.contains(&(dp1_ptr, BTN_LEFT, 1)),
        "DP-1 must receive BTN_LEFT pressed: {:?}",
        rec.buttons
    );
    assert!(
        rec.buttons.contains(&(dp1_ptr, BTN_LEFT, 0)),
        "DP-1 (origin pointer) must receive BTN_LEFT released after cross-display drag: {:?}",
        rec.buttons
    );
    assert!(
        !rec.buttons.contains(&(dp2_ptr, BTN_LEFT, 0)),
        "DP-2 must NOT receive stale BTN_LEFT release: {:?}",
        rec.buttons
    );
    assert!(
        rec.buttons.contains(&(dp1_ptr, BTN_RIGHT, 1))
            && rec.buttons.contains(&(dp1_ptr, BTN_RIGHT, 0)),
        "release_all() must release BTN_RIGHT on originating DP-1 pointer: {:?}",
        rec.buttons
    );
    assert!(
        rec.axis_sources.is_empty(),
        "empty/non-finite pointer_scroll must NEVER emit axis_source: {:?}",
        rec.axis_sources
    );
}

#[test]
fn eis_multimonitor_region_matching_by_connector_name_and_logical_geometry() {
    let (client_sock, server_sock) = UnixStream::pair().unwrap();
    server_sock.set_nonblocking(true).unwrap();
    let motion_abs = Arc::new(Mutex::new(Vec::<(f32, f32)>::new()));
    let motion_abs_bg = Arc::clone(&motion_abs);

    let srv = thread::spawn(move || {
        let ctx = eis::Context::new(server_sock).unwrap();
        let mut handshaker = EisHandshaker::new(&ctx, 1);
        let mut resp = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while resp.is_none() && Instant::now() < deadline {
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
        let seat = resp.connection.seat(1);
        seat.name("default");
        seat.capability(1 << 1, "ei_pointer_absolute");
        seat.done();
        let _ = ctx.flush();

        let mut created = false;
        let mut _held_objects: Vec<Box<dyn std::any::Any>> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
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
                    eis::Request::Seat(_, eis::seat::Request::Bind { .. }) if !created => {
                        created = true;
                        let dev = seat.device(1);
                        dev.name("multi-abs");
                        dev.device_type(eis::device::DeviceType::Virtual);
                        // Region 0: matched by connector_name ("HDMI-A-1")
                        dev.region_mapping_id("HDMI-A-1");
                        dev.region(0, 0, 1920, 1080, 1.0);
                        // Region 1: no mapping_id, matched by logical geometry (1920, 0, 2560, 1440)
                        dev.region(1920, 0, 2560, 1440, 1.0);
                        let p_abs: eis::PointerAbsolute = dev.interface(1);
                        dev.done();
                        dev.resumed(2);
                        let _ = ctx.flush();
                        _held_objects.push(Box::new((dev, p_abs)));
                    }
                    eis::Request::PointerAbsolute(
                        _,
                        eis::pointer_absolute::Request::MotionAbsolute { x, y },
                    ) => {
                        motion_abs_bg.lock().unwrap().push((x, y));
                    }
                    _ => {}
                }
            }
        }
    });

    {
        let mut client = EiInputClient::from_stream(client_sock, "eis-region-match").unwrap();
        client.update_displays(&[
            DisplayTargetGeometry {
                display_id: "phys_primary".to_owned(),
                connector_name: "HDMI-A-1".to_owned(),
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "pico_vdisp_1_0".to_owned(),
                connector_name: "PICODisplay0".to_owned(),
                origin_x: 1920,
                origin_y: 0,
                width: 2560,
                height: 1440,
            },
        ]);
        client.motion_absolute("phys_primary", 0.5, 0.5).unwrap();
        client.motion_absolute("pico_vdisp_1_0", 0.5, 0.5).unwrap();
    }
    srv.join().unwrap();

    let got = motion_abs.lock().unwrap();
    assert_eq!(got.len(), 2, "expected 2 abs motions, got {:?}", *got);
    assert!((got[0].0 - 960.0).abs() < 1.0 && (got[0].1 - 540.0).abs() < 1.0);
    assert!(
        (got[1].0 - 3200.0).abs() < 1.0 && (got[1].1 - 720.0).abs() < 1.0,
        "virtual display must map to Region 1 (1920 + 1280 = 3200, 720), got {:?}",
        got[1]
    );
}

#[test]
fn eis_multi_device_absolute_pointer_selection_and_fractional_scroll_accumulator() {
    let (client_sock, server_sock) = UnixStream::pair().unwrap();
    server_sock.set_nonblocking(true).unwrap();
    let motion_per_dev = Arc::new(Mutex::new(Vec::<(u32, f32, f32)>::new()));
    let scrolls = Arc::new(Mutex::new(Vec::<(i32, i32)>::new()));
    let motion_bg = Arc::clone(&motion_per_dev);
    let scrolls_bg = Arc::clone(&scrolls);

    let srv = thread::spawn(move || {
        let ctx = eis::Context::new(server_sock).unwrap();
        let mut handshaker = EisHandshaker::new(&ctx, 1);
        let mut resp = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while resp.is_none() && Instant::now() < deadline {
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
        let seat = resp.connection.seat(1);
        seat.name("default");
        seat.capability(1 << 1, "ei_pointer_absolute");
        seat.capability(1 << 4, "ei_scroll");
        seat.done();
        let _ = ctx.flush();

        let mut created = false;
        let mut abs_dev_map: HashMap<eis::PointerAbsolute, u32> = HashMap::new();
        let mut _held: Vec<Box<dyn std::any::Any>> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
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
                    eis::Request::Seat(_, eis::seat::Request::Bind { .. }) if !created => {
                        created = true;
                        // Device 1: DP-1 (0, 0, 1920, 1080) + scroll
                        let dev1 = seat.device(1);
                        dev1.name("abs-dev-1");
                        dev1.device_type(eis::device::DeviceType::Virtual);
                        dev1.region_mapping_id("DP-1");
                        dev1.region(0, 0, 1920, 1080, 1.0);
                        let p_abs1: eis::PointerAbsolute = dev1.interface(1);
                        let sc1: eis::Scroll = dev1.interface(1);
                        dev1.done();
                        dev1.resumed(2);
                        abs_dev_map.insert(p_abs1.clone(), 1);

                        // Device 2: separate PointerAbsolute device for PICODisplay0 (1920, 0, 2560, 1440)
                        let dev2 = seat.device(1);
                        dev2.name("abs-dev-2");
                        dev2.device_type(eis::device::DeviceType::Virtual);
                        dev2.region_mapping_id("PICODisplay0");
                        dev2.region(1920, 0, 2560, 1440, 1.0);
                        let p_abs2: eis::PointerAbsolute = dev2.interface(1);
                        dev2.done();
                        dev2.resumed(3);
                        abs_dev_map.insert(p_abs2.clone(), 2);

                        let _ = ctx.flush();
                        _held.push(Box::new((dev1, p_abs1, sc1, dev2, p_abs2)));
                    }
                    eis::Request::PointerAbsolute(
                        obj,
                        eis::pointer_absolute::Request::MotionAbsolute { x, y },
                    ) => {
                        let dev_tag = abs_dev_map.get(&obj).copied().unwrap_or(0);
                        motion_bg.lock().unwrap().push((dev_tag, x, y));
                    }
                    eis::Request::Scroll(_, eis::scroll::Request::ScrollDiscrete { x, y }) => {
                        scrolls_bg.lock().unwrap().push((x, y));
                    }
                    _ => {}
                }
            }
        }
    });

    {
        let mut client = EiInputClient::from_stream(client_sock, "multi-abs-test").unwrap();
        client.update_displays(&[
            DisplayTargetGeometry {
                display_id: "phys_0".to_owned(),
                connector_name: "DP-1".to_owned(),
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "virt_0".to_owned(),
                connector_name: "PICODisplay0".to_owned(),
                origin_x: 1920,
                origin_y: 0,
                width: 2560,
                height: 1440,
            },
        ]);
        client.motion_absolute("phys_0", 0.5, 0.5).unwrap();
        client.motion_absolute("virt_0", 0.5, 0.5).unwrap();
        // Two 0.5-detent vertical scrolls -> two -60 value120 discrete steps; two tiny 1/240
        // detents (0.5 value120 each) accumulate into a single -1 value120 step.
        client.pointer_scroll(0.0, 0.5).unwrap();
        client.pointer_scroll(0.0, 0.5).unwrap();
        client.pointer_scroll(0.0, 1.0 / 240.0).unwrap();
        client.pointer_scroll(0.0, 1.0 / 240.0).unwrap();
    }
    srv.join().unwrap();

    let motions = motion_per_dev.lock().unwrap();
    assert_eq!(motions.len(), 2, "expected 2 motions, got {:?}", *motions);
    assert_eq!(motions[0].0, 1, "phys_0 must route to Device 1");
    assert!((motions[0].1 - 960.0).abs() < 1.0 && (motions[0].2 - 540.0).abs() < 1.0);
    assert_eq!(motions[1].0, 2, "virt_0 must route to Device 2");
    assert!((motions[1].1 - 3200.0).abs() < 1.0 && (motions[1].2 - 720.0).abs() < 1.0);

    let sc = scrolls.lock().unwrap();
    assert_eq!(
        *sc,
        vec![(0, -60), (0, -60), (0, -1)],
        "expected accumulated EIS discrete scroll events"
    );
}

#[test]
fn wayland_button_idempotency_hotunplug_flush_and_fractional_scroll_accumulator() {
    let (client_sock, mut server_sock) = UnixStream::pair().unwrap();

    #[derive(Default)]
    struct HotUnplugRec {
        output_ptrs: HashMap<u32, u32>,
        output_names: HashMap<u32, String>,
        buttons: Vec<(u32, u32, u32)>,
        axis_discretes: Vec<(u32, i32)>,
    }
    let rec = Arc::new(Mutex::new(HotUnplugRec::default()));
    let rec_bg = Arc::clone(&rec);
    let (unplug_tx, unplug_rx) = std::sync::mpsc::channel::<()>();

    let srv = thread::spawn(move || {
        let _ = server_sock.set_read_timeout(Some(Duration::from_millis(30)));
        let mut buf = Vec::new();
        let mut fds = Vec::new();
        let mut registry_id = 0u32;
        let mut ptr_mgr_id = 0u32;
        let mut xdg_mgr_id = 0u32;
        let mut output_obj_names: HashMap<u32, (String, i32, i32, i32, i32)> = HashMap::new();
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if unplug_rx.try_recv().is_ok() && registry_id != 0 {
                // wl_registry::global_remove(name=11) -> hot-unplug DP-2!
                let mut rm = Vec::new();
                encode_wl_message(&mut rm, registry_id, 1, &11u32.to_ne_bytes());
                let _ = server_sock.write_all(&rm);
            }
            let mut pfd = libc::pollfd {
                fd: server_sock.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `&raw mut pfd` is a valid 1-element pollfd for open `server_sock`.
            let prc = unsafe { libc::poll(&raw mut pfd, 1, 15) };
            if prc == 0 {
                continue;
            }
            if prc < 0 || !recv_wl_chunk_with_fds(&server_sock, &mut buf, &mut fds) {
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
                    if op == 0 {
                        let cb = read_wl_u32(body, 0);
                        encode_wl_message(&mut reply, cb, 0, &0u32.to_ne_bytes());
                        encode_wl_message(&mut reply, 1, 1, &cb.to_ne_bytes());
                    } else if op == 1 {
                        registry_id = read_wl_u32(body, 0);
                        for (name, iface, ver) in [
                            (1u32, "wl_seat", 7u32),
                            (2, "zwlr_virtual_pointer_manager_v1", 2),
                            (3, "zxdg_output_manager_v1", 3),
                            (10, "wl_output", 4),
                            (11, "wl_output", 4),
                        ] {
                            let mut g = Vec::new();
                            g.extend_from_slice(&name.to_ne_bytes());
                            encode_wl_string(&mut g, iface);
                            g.extend_from_slice(&ver.to_ne_bytes());
                            encode_wl_message(&mut reply, registry_id, 0, &g);
                        }
                    }
                } else if obj == registry_id && op == 0 {
                    let name = read_wl_u32(body, 0);
                    let slen = read_wl_u32(body, 4) as usize;
                    let padded = (slen + 3) & !3;
                    let new_id = read_wl_u32(body, 8 + padded + 4);
                    match name {
                        2 => ptr_mgr_id = new_id,
                        3 => xdg_mgr_id = new_id,
                        10 => {
                            output_obj_names.insert(new_id, ("DP-1".to_owned(), 0, 0, 1920, 1080));
                            rec_bg
                                .lock()
                                .unwrap()
                                .output_names
                                .insert(new_id, "DP-1".to_owned());
                            let mut nb = Vec::new();
                            encode_wl_string(&mut nb, "DP-1");
                            encode_wl_message(&mut reply, new_id, 4, &nb);
                            encode_wl_message(&mut reply, new_id, 2, &[]);
                        }
                        11 => {
                            output_obj_names
                                .insert(new_id, ("DP-2".to_owned(), 1920, 0, 2560, 1440));
                            rec_bg
                                .lock()
                                .unwrap()
                                .output_names
                                .insert(new_id, "DP-2".to_owned());
                            let mut nb = Vec::new();
                            encode_wl_string(&mut nb, "DP-2");
                            encode_wl_message(&mut reply, new_id, 4, &nb);
                            encode_wl_message(&mut reply, new_id, 2, &[]);
                        }
                        _ => {}
                    }
                } else if obj == xdg_mgr_id && op == 1 {
                    let xdg_id = read_wl_u32(body, 0);
                    let out_id = read_wl_u32(body, 4);
                    if let Some((name, x, y, w, h)) = output_obj_names.get(&out_id) {
                        let mut pos = Vec::new();
                        pos.extend_from_slice(&x.to_ne_bytes());
                        pos.extend_from_slice(&y.to_ne_bytes());
                        encode_wl_message(&mut reply, xdg_id, 0, &pos);
                        let mut szb = Vec::new();
                        szb.extend_from_slice(&w.to_ne_bytes());
                        szb.extend_from_slice(&h.to_ne_bytes());
                        encode_wl_message(&mut reply, xdg_id, 1, &szb);
                        let mut nb = Vec::new();
                        encode_wl_string(&mut nb, name);
                        encode_wl_message(&mut reply, xdg_id, 3, &nb);
                        encode_wl_message(&mut reply, xdg_id, 2, &[]);
                    }
                } else if obj == ptr_mgr_id && op == 2 {
                    let out_id = read_wl_u32(body, 4);
                    let ptr_id = read_wl_u32(body, 8);
                    rec_bg.lock().unwrap().output_ptrs.insert(ptr_id, out_id);
                } else {
                    let mut g = rec_bg.lock().unwrap();
                    if g.output_ptrs.contains_key(&obj) {
                        match op {
                            2 => g
                                .buttons
                                .push((obj, read_wl_u32(body, 4), read_wl_u32(body, 8))),
                            7 => {
                                // axis_discrete(time, axis, value, discrete)
                                let axis = read_wl_u32(body, 4);
                                let disc = read_wl_u32(body, 12) as i32;
                                g.axis_discretes.push((axis, disc));
                            }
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
        let mut backend = WaylandVirtualInputBackend::from_socket(client_sock).unwrap();
        // 1) Duplicate press & orphan release are idempotently ignored.
        backend.motion_absolute("DP-2", 0.5, 0.5).unwrap();
        backend.pointer_button(BTN_LEFT, true).unwrap();
        backend.pointer_button(BTN_LEFT, true).unwrap();
        backend.pointer_button(BTN_MIDDLE, false).unwrap();

        // 2) Hot-unplug DP-2 -> update_displays flushes orphaned BTN_LEFT release on DP-2;
        //    subsequent late Release of BTN_LEFT must be idempotently skipped (never sent to DP-1).
        unplug_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(40));
        backend.update_displays(&[DisplayTargetGeometry {
            display_id: "phys_0".to_owned(),
            connector_name: "DP-1".to_owned(),
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        }]);
        backend.motion_absolute("DP-1", 0.5, 0.5).unwrap();
        backend.pointer_button(BTN_LEFT, false).unwrap();

        // 3) Fractional scroll accumulator: 0.5 + 0.5 -> 1 vertical discrete step (-1);
        //    direction reversal clears remainder so 0.5 then -0.5 + -0.5 -> +1 step.
        backend.pointer_scroll(0.0, 0.5).unwrap();
        backend.pointer_scroll(0.0, 0.5).unwrap();
        backend.pointer_scroll(0.0, 0.5).unwrap();
        backend.pointer_scroll(0.0, -0.5).unwrap();
        backend.pointer_scroll(0.0, -0.5).unwrap();
    }
    srv.join().unwrap();

    let r = rec.lock().unwrap();
    let dp1_ptr = *r
        .output_ptrs
        .iter()
        .find(|&(_, out_id)| r.output_names.get(out_id).map(String::as_str) == Some("DP-1"))
        .expect("DP-1 pointer")
        .0;
    let dp2_ptr = *r
        .output_ptrs
        .iter()
        .find(|&(_, out_id)| r.output_names.get(out_id).map(String::as_str) == Some("DP-2"))
        .expect("DP-2 pointer")
        .0;
    assert_eq!(
        r.buttons
            .iter()
            .filter(|&&(p, b, s)| p == dp2_ptr && b == BTN_LEFT && s == 1)
            .count(),
        1,
        "duplicate Pressed must be idempotently deduplicated: {:?}",
        r.buttons
    );
    assert_eq!(
        r.buttons
            .iter()
            .filter(|&&(p, b, s)| p == dp2_ptr && b == BTN_LEFT && s == 0)
            .count(),
        1,
        "hot-unplugged DP-2 must flush orphaned BTN_LEFT release: {:?}",
        r.buttons
    );
    assert!(
        !r.buttons.iter().any(|&(p, _, _)| p == dp1_ptr),
        "DP-1 must NOT receive orphan BTN_LEFT release after DP-2 hot-unplug: {:?}",
        r.buttons
    );
    assert!(
        !r.buttons.iter().any(|&(_, b, _)| b == BTN_MIDDLE),
        "unpressed BTN_MIDDLE release must be skipped: {:?}",
        r.buttons
    );
    assert_eq!(
        r.axis_discretes,
        vec![(0, -1), (0, 1)],
        "fractional scroll accumulator must emit (-1) then (+1) across reversal"
    );
}
