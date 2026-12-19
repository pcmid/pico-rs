use std::collections::HashMap;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pico_agent::capabilities::{PhysicalDisplayInfo, encode_wl_message, encode_wl_string};
use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
use pico_agent::daemon_core::DaemonCore;
use pico_agent::desktop_input::{
    DesktopInputBackend, DesktopInputInjector, DisplayTargetGeometry, EiInputClient,
    WaylandVirtualInputBackend,
};
use pico_agent::protocol_session::{TransportInboundEvent, attach_tcp_stream, generate_prc1_token};
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, encode_ch1_mux_frame};
use pico_protocol::frame::try_decode_mux_frame;
use pico_protocol::input::evdev::{BTN_LEFT, BTN_RIGHT, KEY_A};
use pico_protocol::messages::{
    InputDeviceEvent, MOTION_ACTION_HOVER_EXIT, MotionEvent, XR_SHELL_SOURCE_CONTROLLER_BUTTON,
    XR_SHELL_SOURCE_DISPLAY_REGION, XrShellInputButtonEvent,
};
use reis::{PendingRequestResult, eis, handshake::EisHandshaker};
use tokio::sync::mpsc;

use crate::common_helpers::*;

#[tokio::test]
async fn shell_button_never_injects_clicks_and_release_all_fires_on_region_leave_hover_exit_and_pch_activate()
 {
    use pico_agent::host_input_capture::{CustomHostCaptureBackend, HostInputCapture};

    let log = Arc::new(Mutex::new(Vec::<MockInputEvent>::new()));
    let shm = Arc::new(TrackingShmWriter::create("stage-a-shell-release-test").unwrap());
    let (mut core, _rx) = DaemonCore::new(shm);
    core.set_desktop_input_injector(DesktopInputInjector::with_backend(Box::new(
        RecordingInputBackend {
            log: Arc::clone(&log),
        },
    )));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer_fut = tokio::net::TcpStream::connect(addr);
    let (srv_res, cli_res) = tokio::join!(listener.accept(), peer_fut);
    let (srv_stream, peer_addr) = srv_res.unwrap();
    let _peer_stream = cli_res.unwrap();

    let (inbound_tx, _inbound_rx) = mpsc::channel(16);
    let conn_id = core.allocate_conn_id();
    let handle = attach_tcp_stream(
        conn_id,
        srv_stream,
        peer_addr,
        generate_prc1_token(),
        false,
        Duration::from_secs(60),
        inbound_tx,
    );
    core.attach_new_transport(handle);
    core.channel_table.register_switch_control(1, &[]).unwrap();

    let grant = core.media_gate.grant();
    let mut session = AuthorizedSession::new(
        "PICO Space Pro".to_owned(),
        "127.0.0.1".to_owned(),
        grant,
        Arc::clone(&core.shm_writer),
    );
    session.physical_displays = vec![PhysicalDisplayInfo {
        display_id: "359063537".to_owned(),
        connector_name: "DP-1".to_owned(),
        display_name: "Test Display".to_owned(),
        origin_x: 0,
        origin_y: 0,
        native_width: 1920,
        native_height: 1080,
        logical_width: 1920,
        logical_height: 1080,
        stream_width: 1920,
        stream_height: 1080,
        refresh_hz: 60,
        rotation_clockwise_degree: 0,
        main_display: true,
        modes: Vec::new(),
    }];
    session.video_streaming_active = true;
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    let send_ch1 = |core: &mut DaemonCore, ev: AuthCh1Event| {
        let mux = encode_ch1_mux_frame(1, &Ch1EventEnvelope::Auth(ev)).unwrap();
        let mut bm = BytesMut::from(mux.as_ref());
        let frame = try_decode_mux_frame(&mut bm).unwrap().unwrap();
        core.handle_transport_event(TransportInboundEvent::Frame { conn_id, frame });
    };

    // 1) XRShellInputButtonEvent (source_type=99 enter/leave, source_type=2 controller button)
    //    must NEVER inject BTN_LEFT or BTN_RIGHT into desktop virtual pointer.
    send_ch1(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 100,
            source_type: XR_SHELL_SOURCE_DISPLAY_REGION,
            button_id: 0,
            active: true,
        }),
    );
    send_ch1(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 110,
            source_type: XR_SHELL_SOURCE_CONTROLLER_BUTTON,
            button_id: 10_004,
            active: true,
        }),
    );
    send_ch1(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 120,
            source_type: XR_SHELL_SOURCE_CONTROLLER_BUTTON,
            button_id: 10_004,
            active: false,
        }),
    );
    // Sentinel keyboard event to ensure worker thread drained all preceding commands.
    send_ch1(
        &mut core,
        AuthCh1Event::InputDevice(InputDeviceEvent::keyboard_uinput(KEY_A, true)),
    );
    wait_for_log_condition(&log, |evs| evs.contains(&MockInputEvent::Key(KEY_A, true)));
    {
        let evs = log.lock().unwrap();
        assert!(
            !evs.iter()
                .any(|e| matches!(e, MockInputEvent::Button(BTN_LEFT | BTN_RIGHT, _))),
            "XRShellInputButtonEvent MUST NEVER inject BTN_LEFT/BTN_RIGHT: {evs:?}"
        );
    }

    // 2) Guard #1: XRShellInputButtonEvent { source_type: 99, active: false } triggers ReleaseAll.
    let release_count_0 = log
        .lock()
        .unwrap()
        .iter()
        .filter(|e| **e == MockInputEvent::ReleaseAll)
        .count();
    send_ch1(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 130,
            source_type: XR_SHELL_SOURCE_DISPLAY_REGION,
            button_id: 0,
            active: false,
        }),
    );
    wait_for_log_condition(&log, |evs| {
        evs.iter()
            .filter(|e| **e == MockInputEvent::ReleaseAll)
            .count()
            > release_count_0
    });

    // 3) Guard #2: MotionEvent { action: MOTION_ACTION_HOVER_EXIT } triggers ReleaseAll.
    let release_count_1 = log
        .lock()
        .unwrap()
        .iter()
        .filter(|e| **e == MockInputEvent::ReleaseAll)
        .count();
    send_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 140,
            display_id: "359063537".to_owned(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_HOVER_EXIT,
            norm_x: 0.5,
            norm_y: 0.5,
            axis_type: 0,
            axis_value: 0,
        }),
    );
    wait_for_log_condition(&log, |evs| {
        evs.iter()
            .filter(|e| **e == MockInputEvent::ReleaseAll)
            .count()
            > release_count_1
    });

    // 4) Guard #3: Entering PC-to-HMD (PCH) State B triggers ReleaseAll.
    struct ImmediateActivateBackend;
    impl CustomHostCaptureBackend for ImmediateActivateBackend {}
    let (cap_tx, cap_rx) = std::sync::mpsc::channel();
    let capture =
        HostInputCapture::spawn_custom(Box::new(ImmediateActivateBackend), Arc::new(cap_tx))
            .unwrap();
    core.set_host_input_capture(Some(capture));
    if let Ok(ready_ev) = cap_rx.recv_timeout(Duration::from_secs(1)) {
        core.handle_host_input_capture_event(ready_ev);
    }
    let release_count_2 = log
        .lock()
        .unwrap()
        .iter()
        .filter(|e| **e == MockInputEvent::ReleaseAll)
        .count();
    send_ch1(
        &mut core,
        AuthCh1Event::PchActive(pico_protocol::messages::PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    wait_for_log_condition(&log, |evs| {
        evs.iter()
            .filter(|e| **e == MockInputEvent::ReleaseAll)
            .count()
            > release_count_2
    });
}

#[test]
fn multimonitor_9digit_display_id_index_fallback_hits_secondary_on_wayland_and_eis() {
    // Part 1: Wayland virtual pointer v2 with two unnamed wl_outputs (no connector names / no xdg_output)
    let (wl_client_sock, mut wl_server_sock) = UnixStream::pair().expect("UnixStream::pair");
    #[derive(Default)]
    struct UnnamedDualWlRec {
        output_id_by_global: HashMap<u32, u32>, // global_name -> output_obj_id
        ptr_output_id: HashMap<u32, u32>,       // ptr_obj_id -> output_obj_id
        abs_targets: Vec<u32>,                  // output_obj_id per motion_absolute
    }
    let wl_rec = Arc::new(Mutex::new(UnnamedDualWlRec::default()));
    let wl_rec_bg = Arc::clone(&wl_rec);

    let wl_srv = thread::spawn(move || {
        let _ = wl_server_sock.set_read_timeout(Some(Duration::from_millis(50)));
        let mut buf = Vec::new();
        let mut fds = Vec::new();
        let mut registry_id = 0u32;
        let mut ptr_mgr_id = 0u32;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if !recv_wl_chunk_with_fds(&wl_server_sock, &mut buf, &mut fds) {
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
                        10 | 11 => {
                            wl_rec_bg
                                .lock()
                                .unwrap()
                                .output_id_by_global
                                .insert(name, new_id);
                            // Deliberately omit wl_output::name and xdg_output so only index fallback applies.
                            encode_wl_message(&mut reply, new_id, 2, &[]);
                        }
                        _ => {}
                    }
                } else if obj == ptr_mgr_id && op == 2 {
                    let out_id = read_wl_u32(body, 4);
                    let ptr_id = read_wl_u32(body, 8);
                    wl_rec_bg
                        .lock()
                        .unwrap()
                        .ptr_output_id
                        .insert(ptr_id, out_id);
                } else if op == 1 {
                    let mut g = wl_rec_bg.lock().unwrap();
                    if let Some(&out_id) = g.ptr_output_id.get(&obj) {
                        g.abs_targets.push(out_id);
                    }
                }
            }
            if cursor > 0 {
                buf.drain(..cursor);
            }
            if !reply.is_empty() && wl_server_sock.write_all(&reply).is_err() {
                break;
            }
        }
    });

    {
        let mut wl_backend = WaylandVirtualInputBackend::from_socket(wl_client_sock).unwrap();
        wl_backend.update_displays(&[
            DisplayTargetGeometry {
                display_id: "100000001".to_owned(),
                connector_name: String::new(),
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "200000002".to_owned(),
                connector_name: String::new(),
                origin_x: 1920,
                origin_y: 0,
                width: 2560,
                height: 1440,
            },
        ]);
        wl_backend.motion_absolute("200000002", 0.5, 0.5).unwrap();
        wl_backend.motion_absolute("100000001", 0.25, 0.25).unwrap();
    }
    wl_srv.join().unwrap();

    {
        let g = wl_rec.lock().unwrap();
        let out0 = *g
            .output_id_by_global
            .get(&10)
            .expect("output global 10 bound");
        let out1 = *g
            .output_id_by_global
            .get(&11)
            .expect("output global 11 bound");
        assert_eq!(
            g.abs_targets,
            vec![out1, out0],
            "9-digit display_id must fall back to displays index on unnamed Wayland outputs"
        );
    }

    // Part 2: EIS multi-region without mapping_id and with unmatched origins
    let (eis_client_sock, eis_server_sock) = UnixStream::pair().unwrap();
    eis_server_sock.set_nonblocking(true).unwrap();
    let eis_motion_abs = Arc::new(Mutex::new(Vec::<(f32, f32)>::new()));
    let eis_motion_abs_bg = Arc::clone(&eis_motion_abs);

    let eis_srv = thread::spawn(move || {
        let ctx = eis::Context::new(eis_server_sock).unwrap();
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
                        dev.name("unnamed-multi-abs");
                        dev.device_type(eis::device::DeviceType::Virtual);
                        // Neither region sets mapping_id nor matches DisplayTargetGeometry origins
                        dev.region(0, 0, 1000, 1000, 1.0);
                        dev.region(3000, 500, 2000, 1000, 1.0);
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
                        eis_motion_abs_bg.lock().unwrap().push((x, y));
                    }
                    _ => {}
                }
            }
        }
    });

    {
        let mut client = EiInputClient::from_stream(eis_client_sock, "eis-index-fallback").unwrap();
        client.update_displays(&[
            DisplayTargetGeometry {
                display_id: "100000001".to_owned(),
                connector_name: String::new(),
                origin_x: 100,
                origin_y: 100,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "200000002".to_owned(),
                connector_name: String::new(),
                origin_x: 2020,
                origin_y: 100,
                width: 2560,
                height: 1440,
            },
        ]);
        client.motion_absolute("200000002", 0.5, 0.5).unwrap();
    }
    eis_srv.join().unwrap();

    let got = eis_motion_abs.lock().unwrap();
    assert_eq!(got.len(), 1, "expected 1 EIS abs motion, got {:?}", *got);
    assert!(
        (got[0].0 - 4000.0).abs() < 1.0 && (got[0].1 - 1000.0).abs() < 1.0,
        "9-digit display_id must select Region 1 (3000 + 0.5*2000 = 4000, 500 + 0.5*1000 = 1000), got {:?}",
        got[0]
    );
}
