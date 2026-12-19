use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use pico_agent::capabilities::{
    WaylandOutputInfo, encode_wl_message, encode_wl_string, probe_physical_displays_from,
};
use pico_agent::desktop_input::DisplayTargetGeometry;
use pico_agent::host_input_capture::{
    DisplayRect, EdgePushDetector, EvdevCaptureEngine, EvdevHotplugEvent, HostCursorPosition,
    HostInputCaptureCommand, HostInputCaptureEvent, HostInputCaptureTier, OuterScreenEdge,
    SharedCursorPosition, probe_evdev_input_capture_with_system,
};
use pico_protocol::ch1::AuthCh1Event;
use pico_protocol::input::evdev::{BTN_LEFT, BTN_RIGHT, KEY_A};
use pico_protocol::messages::{InputDeviceEvent, PchActiveEvent};

use super::daemon_harness::*;
use super::evdev_fakes::*;

// =============================================================================
// 11. HiDPI / Fractional-Scale (`zxdg_output_manager_v1`) & Rotated Multi-Monitor Seams
// =============================================================================

#[test]
fn hidpi_scaled_and_rotated_wayland_outputs_use_logical_geometry_for_multi_monitor_seams() {
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixListener;

    // 1) Unit check on `WaylandOutputInfo::effective_logical_geometry`:
    //    - Fallback without xdg-output: 4K@200% (`scale = 2`) -> 1920x1080;
    //    - Fallback with 90° transform (`transform = 1`) + `scale = 2` -> 1080x1920;
    //    - With `zxdg_output_v1` fractional 1.5x (`logical_size = (2560, 1440)` while `wl_output::scale = 2`) -> exact 2560x1440!
    let out_200 = WaylandOutputInfo {
        origin_x: 0,
        origin_y: 0,
        scale: 2,
        transform: 0,
        ..WaylandOutputInfo::default()
    };
    assert_eq!(
        out_200.effective_logical_geometry(3840, 2160),
        (0, 0, 1920, 1080)
    );
    let out_rot90 = WaylandOutputInfo {
        origin_x: 1920,
        origin_y: 0,
        scale: 2,
        transform: 1, // WL_OUTPUT_TRANSFORM_90
        ..WaylandOutputInfo::default()
    };
    assert_eq!(
        out_rot90.effective_logical_geometry(3840, 2160),
        (1920, 0, 1080, 1920)
    );
    let out_frac150 = WaylandOutputInfo {
        origin_x: 0,
        origin_y: 0,
        scale: 2,
        transform: 0,
        logical_origin: Some((0, 0)),
        logical_size: Some((2560, 1440)),
        ..WaylandOutputInfo::default()
    };
    assert_eq!(
        out_frac150.effective_logical_geometry(3840, 2160),
        (0, 0, 2560, 1440)
    );

    // 2) Full Wayland wire probe with `zxdg_output_manager_v1`:
    //    - Left monitor DP-1: 3840x2160 physical @ 150% fractional scale -> logical (0, 0) 2560x1440
    //    - Right monitor DP-2: 2560x1440 physical @ 100% scale, rotated 90° -> logical (2560, 0) 1440x2560
    let dir = tempfile::tempdir().unwrap();
    let wl_sock = dir.path().join("wayland-hidpi-seam-0");
    let empty_drm = dir.path().join("empty-drm");
    std::fs::create_dir_all(&empty_drm).unwrap();
    let listener = UnixListener::bind(&wl_sock).unwrap();

    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut registry_id = 0u32;
        let mut xdg_mgr_id = 0u32;
        let mut bound_outputs: BTreeMap<u32, u32> = BTreeMap::new();
        let read_u32 = |b: &[u8], off: usize| -> u32 {
            u32::from_ne_bytes(b[off..off + 4].try_into().unwrap())
        };
        while let Ok(n) = sock.read(&mut tmp) {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            let mut reply = Vec::new();
            let mut cur = 0usize;
            while buf.len().saturating_sub(cur) >= 8 {
                let obj = read_u32(&buf, cur);
                let op_sz = read_u32(&buf, cur + 4);
                let op = (op_sz & 0xFFFF) as u16;
                let sz = (op_sz >> 16) as usize;
                if sz < 8 || buf.len() - cur < sz {
                    break;
                }
                let body = &buf[cur + 8..cur + sz];
                cur += sz;
                if obj == 1 && op == 1 {
                    registry_id = read_u32(body, 0);
                    for (name, iface, ver) in [
                        (1u32, "zxdg_output_manager_v1", 3u32),
                        (10, "wl_output", 4),
                        (11, "wl_output", 4),
                    ] {
                        let mut g = Vec::new();
                        g.extend_from_slice(&name.to_ne_bytes());
                        encode_wl_string(&mut g, iface);
                        g.extend_from_slice(&ver.to_ne_bytes());
                        encode_wl_message(&mut reply, registry_id, 0, &g);
                    }
                } else if obj == 1 && op == 0 {
                    let cb = read_u32(body, 0);
                    encode_wl_message(&mut reply, cb, 0, &0u32.to_ne_bytes());
                    encode_wl_message(&mut reply, 1, 1, &cb.to_ne_bytes());
                } else if obj == registry_id && op == 0 {
                    let global_name = read_u32(body, 0);
                    let slen = read_u32(body, 4) as usize;
                    let padded = (slen + 3) & !3;
                    let new_id = read_u32(body, 8 + padded + 4);
                    match global_name {
                        1 => xdg_mgr_id = new_id,
                        10 | 11 => {
                            bound_outputs.insert(new_id, global_name);
                            let (ox, oy, tf, pw, ph, sc, cname) = if global_name == 10 {
                                (0i32, 0i32, 0i32, 3840i32, 2160i32, 2i32, "DP-1")
                            } else {
                                (2560i32, 0i32, 1i32, 2560i32, 1440i32, 1i32, "DP-2")
                            };
                            let mut geom = Vec::new();
                            geom.extend_from_slice(&ox.to_ne_bytes());
                            geom.extend_from_slice(&oy.to_ne_bytes());
                            geom.extend_from_slice(&600i32.to_ne_bytes());
                            geom.extend_from_slice(&340i32.to_ne_bytes());
                            geom.extend_from_slice(&0i32.to_ne_bytes());
                            encode_wl_string(&mut geom, "Vendor");
                            encode_wl_string(&mut geom, cname);
                            geom.extend_from_slice(&tf.to_ne_bytes());
                            encode_wl_message(&mut reply, new_id, 0, &geom);

                            let mut mode = Vec::new();
                            mode.extend_from_slice(&0x3u32.to_ne_bytes());
                            mode.extend_from_slice(&pw.to_ne_bytes());
                            mode.extend_from_slice(&ph.to_ne_bytes());
                            mode.extend_from_slice(&60_000i32.to_ne_bytes());
                            encode_wl_message(&mut reply, new_id, 1, &mode);

                            encode_wl_message(&mut reply, new_id, 3, &sc.to_ne_bytes());
                            let mut nb = Vec::new();
                            encode_wl_string(&mut nb, cname);
                            encode_wl_message(&mut reply, new_id, 4, &nb);
                            encode_wl_message(&mut reply, new_id, 2, &[]);
                        }
                        _ => {}
                    }
                } else if obj == xdg_mgr_id && op == 1 {
                    let xdg_id = read_u32(body, 0);
                    let out_id = read_u32(body, 4);
                    if let Some(&global_name) = bound_outputs.get(&out_id) {
                        let (lx, ly, lw, lh) = if global_name == 10 {
                            (0i32, 0i32, 2560i32, 1440i32)
                        } else {
                            (2560i32, 0i32, 1440i32, 2560i32)
                        };
                        let mut pos = Vec::new();
                        pos.extend_from_slice(&lx.to_ne_bytes());
                        pos.extend_from_slice(&ly.to_ne_bytes());
                        encode_wl_message(&mut reply, xdg_id, 0, &pos);

                        let mut szb = Vec::new();
                        szb.extend_from_slice(&lw.to_ne_bytes());
                        szb.extend_from_slice(&lh.to_ne_bytes());
                        encode_wl_message(&mut reply, xdg_id, 1, &szb);
                        encode_wl_message(&mut reply, xdg_id, 2, &[]);
                    }
                }
            }
            if cur > 0 {
                buf.drain(0..cur);
            }
            if !reply.is_empty() && sock.write_all(&reply).is_err() {
                break;
            }
        }
    });

    let displays = probe_physical_displays_from(Some(&wl_sock), &empty_drm);
    let _ = server.join();
    assert_eq!(displays.len(), 2);
    // Wire `DisplayInfo` preserves physical stream resolution (3840x2160), while logical geometry is 2560x1440!
    assert_eq!(displays[0].stream_width, 3840);
    assert_eq!(displays[0].stream_height, 2160);
    assert_eq!(displays[0].logical_width, 2560);
    assert_eq!(displays[0].logical_height, 1440);
    let wire0 = displays[0].to_wire_display_info();
    assert_eq!(wire0.current_resolution.unwrap().width, 3840.0);

    assert_eq!(displays[1].origin_x, 2560);
    assert_eq!(displays[1].logical_width, 1440);
    assert_eq!(displays[1].logical_height, 2560);

    let targets: Vec<DisplayTargetGeometry> =
        displays.iter().map(DisplayTargetGeometry::from).collect();
    let rects: Vec<DisplayRect> = targets
        .iter()
        .map(|t| DisplayRect {
            display_id: t.display_id.clone(),
            x: t.origin_x,
            y: t.origin_y,
            width: t.width,
            height: t.height,
        })
        .collect();

    // Crossing the internal seam from left HiDPI DP-1 (`x = 2559`) into right DP-2 (`origin_x = 2560`)
    // by >= 48px MUST be recognized as an internal seam and NEVER hijack the cursor into PCH!
    let mut detector = EdgePushDetector::default();
    detector.set_displays(rects);
    let seam_cursor = HostCursorPosition {
        display_id: displays[0].display_id.clone(),
        x: 2559,
        y: 720,
        output_width: 2560,
        output_height: 1440,
    };
    assert!(
        detector
            .on_relative_motion(80, 0, Some(&seam_cursor), false, Instant::now())
            .is_none(),
        "HiDPI internal multi-monitor seam must NOT falsely trigger outer-edge PCH entry"
    );

    // Pushing left against DP-1's true outer left edge (`x = 0`) >= 48px DOES trigger PCH!
    let outer_left = HostCursorPosition {
        display_id: displays[0].display_id.clone(),
        x: 0,
        y: 720,
        output_width: 2560,
        output_height: 1440,
    };
    let triggered = detector
        .on_relative_motion(-60, 0, Some(&outer_left), false, Instant::now())
        .expect("true outer left edge must trigger PCH entry");
    assert_eq!(triggered.edge, OuterScreenEdge::Left);
}

// =============================================================================
// 12. Keyboard-Only Host Rejection, Hotplug Capability Sync & Unplugged Press Drain
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_only_host_reports_unavailable_and_hotplug_syncs_capabilities_and_drains_unplugged_presses()
 {
    // 1) Host with ONLY a readable keyboard and NO `EV_REL` mouse:
    //    `probe_evdev_input_capture_with_system` MUST return `false`, and `EvdevCaptureEngine`
    //    MUST report `BackendUnavailable` until a real mouse is hotplugged!
    let reg = FakeEvdevRegistry::default();
    let kbd = reg.add_device(make_kbd_info(
        "/dev/input/event2",
        "Built-in Laptop Keyboard",
        0x11,
        0x0001,
        0x0001,
        6002,
    ));
    let mut probe_sys = FakeEvdevSystem {
        registry: reg.clone(),
    };
    assert!(
        !probe_evdev_input_capture_with_system(&mut probe_sys),
        "keyboard-only machine without EV_REL mouse must probe false"
    );

    let sink = VecEventSink::default();
    let mut engine = EvdevCaptureEngine::new(
        Box::new(FakeEvdevSystem {
            registry: reg.clone(),
        }),
        SharedCursorPosition::new(),
    );
    let now = Instant::now();
    engine.initial_scan(&sink);
    let init_evs = sink.drain();
    assert!(
        init_evs
            .iter()
            .any(|e| matches!(e, HostInputCaptureEvent::BackendUnavailable { .. })),
        "keyboard-only machine must emit BackendUnavailable"
    );

    // DaemonCore receiving BackendUnavailable must sync `host_capabilities.desktop_portal.evdev_input_capture = false`
    // and refuse headset `PCHActiveEvent(true)` while keeping `effective_desktop_paint_cursors() == true`!
    let (mut core, mut peer, _cap_state, _cap_rx, _ops) =
        make_authorized_core("kbd-only-cap-sync", false, false).await;
    let _ = peer.drain_ch1(Duration::from_millis(50)).await;
    core.handle_host_input_capture_event(HostInputCaptureEvent::BackendUnavailable {
        reason: "no mouse".to_owned(),
    });
    assert!(
        !core
            .build_current_state_view()
            .host_capabilities
            .desktop_portal
            .evdev_input_capture
    );
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    assert!(!core.is_pch_control_engaged());
    assert!(
        core.effective_desktop_paint_cursors(),
        "desktop embedded cursor must remain visible when mouse capture is unavailable"
    );
    let _ = peer.drain_ch1(Duration::from_millis(50)).await;

    // Hotplugging a mouse transitions `EvdevCaptureEngine` to `BackendReady(LinuxEvdev)` and
    // syncs `DaemonCore` `evdev_input_capture = true`!
    let mouse1 = reg.add_device(make_mouse_info(
        "/dev/input/event3",
        "USB Mouse 1",
        0x03,
        0x046d,
        0xc077,
        6003,
        false,
    ));
    engine.handle_hotplug(
        EvdevHotplugEvent::AddedOrChanged("/dev/input/event3".to_owned()),
        &sink,
    );
    let hp_evs = sink.drain();
    assert!(hp_evs.iter().any(|e| matches!(
        e,
        HostInputCaptureEvent::BackendReady {
            tier: HostInputCaptureTier::LinuxEvdev,
            ..
        }
    )));
    core.handle_host_input_capture_event(HostInputCaptureEvent::BackendReady {
        tier: HostInputCaptureTier::LinuxEvdev,
        backend_name: "linux-evdev".to_owned(),
    });
    assert!(
        core.build_current_state_view()
            .host_capabilities
            .desktop_portal
            .evdev_input_capture
    );

    // 2) Device unplugged while holding mouse buttons and keyboard keys in State B:
    //    - Attach a second mouse `event4` to verify multi-mouse ref/hold deduplication as well.
    let mouse2 = reg.add_device(make_mouse_info(
        "/dev/input/event4",
        "USB Mouse 2",
        0x03,
        0x046d,
        0xc078,
        6004,
        false,
    ));
    engine.handle_hotplug(
        EvdevHotplugEvent::AddedOrChanged("/dev/input/event4".to_owned()),
        &sink,
    );
    engine.handle_command(
        HostInputCaptureCommand::EnterPch {
            keyboard_forward: true,
        },
        now,
        &sink,
    );
    let _ = sink.drain();

    // Press BTN_LEFT + BTN_RIGHT on mouse1, BTN_RIGHT on mouse2, and KEY_A on kbd:
    push_key_syn(&mouse1, BTN_LEFT as u16, true);
    push_key_syn(&mouse1, BTN_RIGHT as u16, true);
    push_key_syn(&mouse2, BTN_RIGHT as u16, true);
    push_key_syn(&kbd, KEY_A, true);
    engine.poll_all_devices(now, &sink);
    let _ = sink.drain();

    // Suddenly unplug `mouse1` (`ENODEV`) and `kbd` (`Hotplug::Removed`) while buttons/keys are held!
    mouse1.lock().unwrap().disconnect_on_read = true;
    engine.poll_device("/dev/input/event3", now, &sink);
    reg.remove_device("/dev/input/event2");
    engine.handle_hotplug(
        EvdevHotplugEvent::Removed("/dev/input/event2".to_owned()),
        &sink,
    );

    let unplug_evs = sink.drain();
    // BTN_LEFT (held ONLY by unplugged mouse1) and KEY_A (held by unplugged kbd) MUST immediately emit release!
    let left_up = InputDeviceEvent::mouse_button_evdev(BTN_LEFT, false).unwrap();
    let right_up = InputDeviceEvent::mouse_button_evdev(BTN_RIGHT, false).unwrap();
    let key_a_up = InputDeviceEvent::keyboard_uinput(KEY_A, false);
    assert!(
        unplug_evs
            .iter()
            .any(|e| matches!(e, HostInputCaptureEvent::InputDevice(ev) if *ev == left_up)),
        "unplugging mouse1 while BTN_LEFT is held must immediately emit BTN_LEFT release; got {unplug_evs:?}"
    );
    assert!(
        unplug_evs
            .iter()
            .any(|e| matches!(e, HostInputCaptureEvent::InputDevice(ev) if *ev == key_a_up)),
        "unplugging keyboard while KEY_A is held must immediately emit KEY_A release; got {unplug_evs:?}"
    );
    assert!(
        !unplug_evs
            .iter()
            .any(|e| matches!(e, HostInputCaptureEvent::InputDevice(ev) if *ev == right_up)),
        "BTN_RIGHT is still held on connected mouse2, so it must NOT release prematurely"
    );

    // Unplugging the last mouse (`mouse2`) releases BTN_RIGHT AND transitions back to BackendUnavailable!
    reg.remove_device("/dev/input/event4");
    engine.handle_hotplug(
        EvdevHotplugEvent::Removed("/dev/input/event4".to_owned()),
        &sink,
    );
    let last_unplug_evs = sink.drain();
    assert!(
        last_unplug_evs
            .iter()
            .any(|e| matches!(e, HostInputCaptureEvent::InputDevice(ev) if *ev == right_up)),
        "unplugging last mouse holding BTN_RIGHT must emit BTN_RIGHT release"
    );
    assert!(
        last_unplug_evs
            .iter()
            .any(|e| matches!(e, HostInputCaptureEvent::BackendUnavailable { .. })),
        "unplugging the last mouse must emit BackendUnavailable"
    );
}
