use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pico_agent::desktop_input::{
    DesktopInputBackend, DisplayTargetGeometry, WaylandVirtualInputBackend,
};
use pico_agent::virtual_display::{
    RealWaylandOutputWaiter, VirtualDisplayError, WaylandOutputReadinessWaiter,
};

// =============================================================================
// 4. Real Wayland wl_output readiness waiter + hot-added virtual wl_output input targeting
// =============================================================================

fn push_wl_msg(out: &mut Vec<u8>, obj_id: u32, opcode: u16, body: &[u8]) {
    let size = (8 + body.len()) as u16;
    out.extend_from_slice(&obj_id.to_ne_bytes());
    let word = ((size as u32) << 16) | (opcode as u32);
    out.extend_from_slice(&word.to_ne_bytes());
    out.extend_from_slice(body);
}

fn push_wl_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let len_with_nul = (bytes.len() + 1) as u32;
    out.extend_from_slice(&len_with_nul.to_ne_bytes());
    out.extend_from_slice(bytes);
    out.push(0);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn encode_wl_global_event(
    out: &mut Vec<u8>,
    registry_id: u32,
    name: u32,
    iface: &str,
    version: u32,
) {
    let mut body = Vec::new();
    body.extend_from_slice(&name.to_ne_bytes());
    push_wl_str(&mut body, iface);
    body.extend_from_slice(&version.to_ne_bytes());
    push_wl_msg(out, registry_id, 0, &body);
}

#[allow(clippy::too_many_arguments)]
fn encode_wl_output_metadata(
    out: &mut Vec<u8>,
    out_id: u32,
    name: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    refresh_mhz: i32,
) {
    let mut geom = Vec::new();
    geom.extend_from_slice(&x.to_ne_bytes());
    geom.extend_from_slice(&y.to_ne_bytes());
    geom.extend_from_slice(&600i32.to_ne_bytes());
    geom.extend_from_slice(&340i32.to_ne_bytes());
    geom.extend_from_slice(&0i32.to_ne_bytes());
    push_wl_str(&mut geom, "PICO");
    push_wl_str(&mut geom, name);
    geom.extend_from_slice(&0i32.to_ne_bytes());
    push_wl_msg(out, out_id, 0, &geom);

    let mut mode = Vec::new();
    mode.extend_from_slice(&3u32.to_ne_bytes()); // current | preferred
    mode.extend_from_slice(&w.to_ne_bytes());
    mode.extend_from_slice(&h.to_ne_bytes());
    mode.extend_from_slice(&refresh_mhz.to_ne_bytes());
    push_wl_msg(out, out_id, 1, &mode);

    let mut nm = Vec::new();
    push_wl_str(&mut nm, name);
    push_wl_msg(out, out_id, 4, &nm);

    push_wl_msg(out, out_id, 2, &[]); // done
}

#[test]
fn wayland_real_output_waiter_detects_delayed_virtual_output_and_times_out_when_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let wl_sock = tmp.path().join("mock-wayland-0");
    let listener = UnixListener::bind(&wl_sock).unwrap();
    listener.set_nonblocking(true).unwrap();

    let advertise_virtual = Arc::new(AtomicBool::new(false));
    let fragment_writes = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let accept_count = Arc::new(AtomicU32::new(0));
    let adv_bg = Arc::clone(&advertise_virtual);
    let frag_bg = Arc::clone(&fragment_writes);
    let stop_bg = Arc::clone(&stop);
    let accepts_bg = Arc::clone(&accept_count);

    let write_maybe_fragmented = |conn: &mut UnixStream, bytes: &[u8], frag: bool| -> bool {
        if bytes.len() > 4 && frag {
            let mid = bytes.len() / 2;
            if conn.write_all(&bytes[..mid]).is_err() {
                return false;
            }
            let _ = conn.flush();
            thread::sleep(Duration::from_millis(8));
            conn.write_all(&bytes[mid..]).is_ok()
        } else {
            conn.write_all(bytes).is_ok()
        }
    };

    let srv = thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    accepts_bg.fetch_add(1, Ordering::AcqRel);
                    let _ = conn.set_read_timeout(Some(Duration::from_millis(10)));
                    let mut buf = Vec::new();
                    let mut tmp_b = [0u8; 2048];
                    let mut registry_id = 0u32;
                    let mut pushed_virtual = false;
                    while !stop_bg.load(Ordering::Acquire) {
                        if registry_id != 0 && !pushed_virtual && adv_bg.load(Ordering::Acquire) {
                            let mut push = Vec::new();
                            encode_wl_global_event(&mut push, registry_id, 11, "wl_output", 4);
                            if !write_maybe_fragmented(
                                &mut conn,
                                &push,
                                frag_bg.load(Ordering::Acquire),
                            ) {
                                break;
                            }
                            pushed_virtual = true;
                        }
                        match conn.read(&mut tmp_b) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp_b[..n]);
                                let mut reply = Vec::new();
                                let mut off = 0usize;
                                while off + 8 <= buf.len() {
                                    let obj =
                                        u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap());
                                    let word = u32::from_ne_bytes(
                                        buf[off + 4..off + 8].try_into().unwrap(),
                                    );
                                    let sz = (word >> 16) as usize;
                                    let op = (word & 0xFFFF) as u16;
                                    if sz < 8 || off + sz > buf.len() {
                                        break;
                                    }
                                    let body = &buf[off + 8..off + sz];
                                    off += sz;

                                    if obj == 1 && op == 1 {
                                        registry_id =
                                            u32::from_ne_bytes(body[0..4].try_into().unwrap());
                                        encode_wl_global_event(
                                            &mut reply,
                                            registry_id,
                                            10,
                                            "wl_output",
                                            4,
                                        );
                                        if adv_bg.load(Ordering::Acquire) {
                                            encode_wl_global_event(
                                                &mut reply,
                                                registry_id,
                                                11,
                                                "wl_output",
                                                4,
                                            );
                                            pushed_virtual = true;
                                        }
                                    } else if obj == 1 && op == 0 {
                                        let cb = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                                        push_wl_msg(&mut reply, cb, 0, &0u32.to_ne_bytes());
                                    } else if obj == registry_id && op == 0 {
                                        let global_name =
                                            u32::from_ne_bytes(body[0..4].try_into().unwrap());
                                        let new_id = u32::from_ne_bytes(
                                            body[body.len() - 4..].try_into().unwrap(),
                                        );
                                        if global_name == 10 {
                                            encode_wl_output_metadata(
                                                &mut reply, new_id, "DP-1", 0, 0, 3840, 2160,
                                                60_000,
                                            );
                                        } else if global_name == 11 {
                                            encode_wl_output_metadata(
                                                &mut reply,
                                                new_id,
                                                "PICODisplay0",
                                                3840,
                                                0,
                                                2560,
                                                1440,
                                                90_000,
                                            );
                                        }
                                    }
                                }
                                if off > 0 {
                                    buf.drain(0..off);
                                }
                                if !reply.is_empty()
                                    && !write_maybe_fragmented(
                                        &mut conn,
                                        &reply,
                                        frag_bg.load(Ordering::Acquire),
                                    )
                                {
                                    break;
                                }
                            }
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) => {}
                            Err(_) => break,
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let waiter = RealWaylandOutputWaiter::for_socket(wl_sock.clone());

    // Missing output times out cleanly using strictly 1 persistent Wayland connection (zero short-connection polling)
    let err = waiter.wait_for_output("PICODisplay0", Duration::from_millis(90));
    assert!(matches!(err, Err(VirtualDisplayError::WaylandReadiness(_))));
    assert_eq!(
        accept_count.load(Ordering::Acquire),
        1,
        "wait_for_output timeout must hold a single Wayland connection without short-connection polling"
    );

    // Delayed virtual wl_output advertisement with fragmented half-frame socket writes (triggering WouldBlock on non-blocking Wayland fd) succeeds over a single persistent connection
    fragment_writes.store(true, Ordering::Release);
    accept_count.store(0, Ordering::Release);
    let adv_trigger = Arc::clone(&advertise_virtual);
    let trigger_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        adv_trigger.store(true, Ordering::Release);
    });
    let ready = waiter
        .wait_for_output("PICODisplay0", Duration::from_secs(2))
        .expect("waiter should survive WouldBlock on fragmented frames and detect hot-added PICODisplay0");
    trigger_thread.join().unwrap();
    assert_eq!(
        accept_count.load(Ordering::Acquire),
        1,
        "wait_for_output hotplug must receive registry global push on a single Wayland connection"
    );

    assert_eq!(ready.output_name, "PICODisplay0");
    assert_eq!((ready.origin_x, ready.origin_y), (3840, 0));
    assert_eq!(
        (ready.width, ready.height, ready.refresh_hz),
        (2560, 1440, 90)
    );

    let probed = pico_agent::capabilities::probe_wayland_socket(&wl_sock);
    assert_eq!(
        probed.outputs.len(),
        2,
        "probe_wayland_socket must also handle WouldBlock on fragmented Wayland frames"
    );

    stop.store(true, Ordering::Release);
    srv.join().unwrap();
}

#[test]
fn wayland_virtual_input_hotplug_virtual_wl_output_routes_v2_pointer_to_new_output() {
    let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
    let trigger_hotplug = Arc::new(AtomicBool::new(false));
    let trigger_bg = Arc::clone(&trigger_hotplug);
    let output_ptr_targets = Arc::new(Mutex::new(Vec::<(u32, u32)>::new()));
    let motion_events = Arc::new(Mutex::new(Vec::<(u32, u32, u32)>::new()));
    let ptr_targets_bg = Arc::clone(&output_ptr_targets);
    let motion_bg = Arc::clone(&motion_events);

    let srv = thread::spawn(move || {
        let _ = server_sock.set_read_timeout(Some(Duration::from_secs(3)));
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut registry_id = 0u32;
        let mut ptr_mgr_id = 0u32;
        let mut hotplug_sent = false;
        let mut output_id_to_global: HashMap<u32, u32> = HashMap::new();
        let mut ptr_ids: Vec<u32> = Vec::new();

        while let Ok(n) = server_sock.read(&mut tmp) {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            let mut reply = Vec::new();
            let mut off = 0usize;
            while off + 8 <= buf.len() {
                let obj = u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap());
                let word = u32::from_ne_bytes(buf[off + 4..off + 8].try_into().unwrap());
                let sz = (word >> 16) as usize;
                let op = (word & 0xFFFF) as u16;
                if sz < 8 || off + sz > buf.len() {
                    break;
                }
                let body = &buf[off + 8..off + sz];
                off += sz;

                if obj == 1 && op == 1 {
                    registry_id = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                    encode_wl_global_event(&mut reply, registry_id, 1, "wl_seat", 5);
                    encode_wl_global_event(&mut reply, registry_id, 2, "wl_output", 4);
                    encode_wl_global_event(
                        &mut reply,
                        registry_id,
                        3,
                        "zwlr_virtual_pointer_manager_v1",
                        2,
                    );
                } else if obj == 1 && op == 0 {
                    let cb = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                    if trigger_bg.load(Ordering::Acquire) && !hotplug_sent {
                        hotplug_sent = true;
                        encode_wl_global_event(&mut reply, registry_id, 4, "wl_output", 4);
                    }
                    push_wl_msg(&mut reply, cb, 0, &0u32.to_ne_bytes());
                } else if obj == registry_id && op == 0 {
                    let global_name = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                    let new_id = u32::from_ne_bytes(body[body.len() - 4..].try_into().unwrap());
                    match global_name {
                        2 => {
                            output_id_to_global.insert(new_id, 2);
                            encode_wl_output_metadata(
                                &mut reply, new_id, "DP-1", 0, 0, 3840, 2160, 60_000,
                            );
                        }
                        3 => ptr_mgr_id = new_id,
                        4 => {
                            output_id_to_global.insert(new_id, 4);
                            encode_wl_output_metadata(
                                &mut reply,
                                new_id,
                                "PICODisplay0",
                                3840,
                                0,
                                2560,
                                1440,
                                90_000,
                            );
                        }
                        _ => {}
                    }
                } else if obj == ptr_mgr_id && op == 0 {
                    let new_ptr_id = u32::from_ne_bytes(body[4..8].try_into().unwrap());
                    ptr_ids.push(new_ptr_id);
                } else if obj == ptr_mgr_id && op == 2 {
                    // create_virtual_pointer_with_output(seat, output, id)
                    let out_obj_id = u32::from_ne_bytes(body[4..8].try_into().unwrap());
                    let new_ptr_id = u32::from_ne_bytes(body[8..12].try_into().unwrap());
                    let out_global = output_id_to_global.get(&out_obj_id).copied().unwrap_or(0);
                    ptr_ids.push(new_ptr_id);
                    ptr_targets_bg
                        .lock()
                        .unwrap()
                        .push((new_ptr_id, out_global));
                } else if ptr_ids.contains(&obj) && op == 1 {
                    // motion_absolute(time, x, y, x_extent, y_extent)
                    let x = u32::from_ne_bytes(body[4..8].try_into().unwrap());
                    let y = u32::from_ne_bytes(body[8..12].try_into().unwrap());
                    motion_bg.lock().unwrap().push((obj, x, y));
                }
            }
            if off > 0 {
                buf.drain(0..off);
            }
            if !reply.is_empty() && server_sock.write_all(&reply).is_err() {
                break;
            }
        }
    });

    {
        let mut backend =
            WaylandVirtualInputBackend::from_socket(client_sock).expect("connect mock Wayland");
        // Hot-add PICODisplay0 wl_output AFTER backend initialization
        trigger_hotplug.store(true, Ordering::Release);
        backend.update_displays(&[
            DisplayTargetGeometry {
                display_id: "phys_dp1".to_owned(),
                connector_name: "DP-1".to_owned(),
                origin_x: 0,
                origin_y: 0,
                width: 3840,
                height: 2160,
            },
            DisplayTargetGeometry {
                display_id: "pico_vdisp_1_0".to_owned(),
                connector_name: "PICODisplay0".to_owned(),
                origin_x: 3840,
                origin_y: 0,
                width: 2560,
                height: 1440,
            },
        ]);
        backend
            .motion_absolute("pico_vdisp_1_0", 0.5, 0.5)
            .expect("absolute motion to hot-added virtual output must succeed");
    }

    srv.join().unwrap();

    let targets = output_ptr_targets.lock().unwrap();
    let vdisp_ptr = targets
        .iter()
        .find(|&&(_, out_global)| out_global == 4)
        .map(|&(ptr_id, _)| ptr_id)
        .expect(
            "v2 virtual pointer must bind directly to hot-added PICODisplay0 wl_output (global 4)",
        );
    let motions = motion_events.lock().unwrap();
    assert!(
        motions.iter().any(|&(ptr_id, x, y)| {
            ptr_id == vdisp_ptr && (x as i32 - 32768).abs() <= 1 && (y as i32 - 32768).abs() <= 1
        }),
        "pointer motion must target PICODisplay0's output-bound pointer, got {motions:?}"
    );
}
