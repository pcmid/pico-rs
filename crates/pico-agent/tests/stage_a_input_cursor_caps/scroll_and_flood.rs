use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use pico_agent::capabilities::{encode_wl_message, encode_wl_string};
use pico_agent::desktop_input::{
    DesktopInputBackend, DesktopInputInjector, DesktopInputTier, DisplayTargetGeometry,
    EiInputClient, WaylandVirtualInputBackend, normalize_motion_scroll_detents,
    standard_us_evdev_xkb_keymap,
};
use pico_protocol::input::evdev::{BTN_EXTRA, BTN_LEFT, BTN_SIDE, KEY_A, KEY_BACK, KEY_FORWARD};
use pico_protocol::input::{
    MOTION_AXIS_HSCROLL, MOTION_AXIS_VSCROLL, MOUSE_BTN_EXTRA, MOUSE_BTN_SIDE,
    PICO_WHEEL_UNITS_PER_DETENT,
};
use pico_protocol::messages::{
    HMD_MOUSE_SCROLL_KEYCODE, InputDeviceEvent, InputDeviceType, MOTION_ACTION_HOVER_MOVE,
    MOTION_ACTION_SCROLL, MotionEvent, Point2D,
};
use reis::{PendingRequestResult, eis, handshake::EisHandshaker};

use crate::common_helpers::*;

#[test]
fn desktop_input_wheel_detent_scaling_across_wayland_eis_uinput_and_motion_event() {
    // 1) MotionEvent scroll normalization: per Android MotionEvent specification
    //    (AXIS_VSCROLL / AXIS_HSCROLL), values are already logical wheel detents with zero guessing.
    assert!((normalize_motion_scroll_detents(1) - 1.0).abs() < 1e-6);
    assert!((normalize_motion_scroll_detents(-3) + 3.0).abs() < 1e-6);
    assert!((normalize_motion_scroll_detents(12) - 12.0).abs() < 1e-6);
    assert!((normalize_motion_scroll_detents(60) - 60.0).abs() < 1e-6);
    assert!((normalize_motion_scroll_detents(-120) + 120.0).abs() < 1e-6);

    // 3) InputDeviceEvent(keycode=101, ±20.0) -> DesktopInputInjector -> logical ±1.0 detents
    //    (and uinput REL_WHEEL = dy.round() == ±1, NOT ±20).
    struct FloatScrollBackend {
        scrolls: Arc<Mutex<Vec<(f32, f32)>>>,
    }
    impl DesktopInputBackend for FloatScrollBackend {
        fn tier(&self) -> DesktopInputTier {
            DesktopInputTier::Custom
        }
        fn update_displays(&mut self, _: &[DisplayTargetGeometry]) {}
        fn motion_absolute(&mut self, _: &str, _: f32, _: f32) -> Result<(), String> {
            Ok(())
        }
        fn motion_relative(&mut self, _: f32, _: f32) -> Result<(), String> {
            Ok(())
        }
        fn pointer_button(&mut self, _: u32, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
            self.scrolls.lock().unwrap().push((dx, dy));
            Ok(())
        }
        fn key(&mut self, _: u16, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    let scroll_log = Arc::new(Mutex::new(Vec::<(f32, f32)>::new()));
    let mut injector = DesktopInputInjector::with_backend(Box::new(FloatScrollBackend {
        scrolls: Arc::clone(&scroll_log),
    }));
    injector.handle_input_device_event(&InputDeviceEvent::mouse_scroll(
        PICO_WHEEL_UNITS_PER_DETENT,
        PICO_WHEEL_UNITS_PER_DETENT,
    ));
    injector.handle_input_device_event(&InputDeviceEvent::mouse_scroll(
        -PICO_WHEEL_UNITS_PER_DETENT,
        -PICO_WHEEL_UNITS_PER_DETENT,
    ));
    injector.handle_motion_event(&MotionEvent {
        display_id: "DP-1".to_owned(),
        action: MOTION_ACTION_SCROLL,
        norm_x: 0.5,
        norm_y: 0.5,
        axis_type: MOTION_AXIS_VSCROLL,
        axis_value: -1,
        hmd_timestamp_ms: 0,
        source_or_tool_type: 0,
    });
    injector.handle_motion_event(&MotionEvent {
        display_id: "DP-1".to_owned(),
        action: MOTION_ACTION_SCROLL,
        norm_x: 0.5,
        norm_y: 0.5,
        axis_type: MOTION_AXIS_HSCROLL,
        axis_value: 2,
        hmd_timestamp_ms: 0,
        source_or_tool_type: 0,
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while scroll_log.lock().unwrap().len() < 4 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    injector.shutdown();

    let scrolls = scroll_log.lock().unwrap().clone();
    assert_eq!(scrolls.len(), 4);
    assert!((scrolls[0].0 - 1.0).abs() < 0.01 && (scrolls[0].1 - 1.0).abs() < 0.01);
    assert_eq!(
        scrolls[0].0.round() as i32,
        1,
        "uinput REL_HWHEEL must be 1 detent, not 100"
    );
    assert_eq!(
        scrolls[0].1.round() as i32,
        1,
        "uinput REL_WHEEL must be 1 detent, not 100"
    );
    assert!((scrolls[1].0 + 1.0).abs() < 0.01 && (scrolls[1].1 + 1.0).abs() < 0.01);
    assert!((scrolls[2].0).abs() < 0.01 && (scrolls[2].1 + 1.0).abs() < 0.01);
    assert!((scrolls[3].0 - 2.0).abs() < 0.01 && (scrolls[3].1).abs() < 0.01);

    // 4) Wayland backend with +20.0 wire -> 1.0 detent -> axis ≈ ∓15.0, discrete == ∓1 (NOT 20).
    let (wl_client, mut wl_server) = UnixStream::pair().unwrap();
    let wl_recorded = Arc::new(Mutex::new(RecordedWaylandInputOps::default()));
    let wl_rec_bg = Arc::clone(&wl_recorded);
    let wl_srv = thread::spawn(move || {
        let _ = wl_server.set_read_timeout(Some(Duration::from_millis(50)));
        let mut buf = Vec::new();
        let mut fds = Vec::new();
        let mut registry_id = 0u32;
        let mut ptr_mgr_id = 0u32;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !recv_wl_chunk_with_fds(&wl_server, &mut buf, &mut fds) {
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
                    if name == 2 {
                        ptr_mgr_id = new_id;
                    }
                } else if obj == ptr_mgr_id && op == 0 {
                    wl_rec_bg.lock().unwrap().created_default_ptr_id = Some(read_wl_u32(body, 4));
                } else {
                    let mut g = wl_rec_bg.lock().unwrap();
                    if g.created_default_ptr_id == Some(obj) {
                        match op {
                            5 => g.axis_sources.push(read_wl_u32(body, 0)),
                            7 => g.axis_events.push((
                                read_wl_u32(body, 4),
                                read_wl_fixed(body, 8),
                                Some(read_wl_i32(body, 12)),
                            )),
                            _ => {}
                        }
                    }
                }
            }
            if cursor > 0 {
                buf.drain(0..cursor);
            }
            if !reply.is_empty() && wl_server.write_all(&reply).is_err() {
                break;
            }
        }
    });
    {
        let mut wl_backend = WaylandVirtualInputBackend::from_socket(wl_client).unwrap();
        // Feed converted detents from +20.0 wire wheel up/right and -20.0 wire wheel down/left.
        wl_backend
            .pointer_scroll(
                PICO_WHEEL_UNITS_PER_DETENT / PICO_WHEEL_UNITS_PER_DETENT,
                PICO_WHEEL_UNITS_PER_DETENT / PICO_WHEEL_UNITS_PER_DETENT,
            )
            .unwrap();
        wl_backend
            .pointer_scroll(
                -PICO_WHEEL_UNITS_PER_DETENT / PICO_WHEEL_UNITS_PER_DETENT,
                -PICO_WHEEL_UNITS_PER_DETENT / PICO_WHEEL_UNITS_PER_DETENT,
            )
            .unwrap();
    }
    wl_srv.join().unwrap();
    let wl_rec = wl_recorded.lock().unwrap();
    assert!(
        wl_rec
            .axis_events
            .iter()
            .any(|&(ax, val, disc)| ax == 0 && (val + 15.0).abs() < 0.2 && disc == Some(-1)),
        "expected vertical up=-15.0 discrete=-1, got {:?}",
        wl_rec.axis_events
    );
    assert!(
        wl_rec
            .axis_events
            .iter()
            .any(|&(ax, val, disc)| ax == 1 && (val - 15.0).abs() < 0.2 && disc == Some(1)),
        "expected horizontal right=+15.0 discrete=+1, got {:?}",
        wl_rec.axis_events
    );
    assert!(
        wl_rec
            .axis_events
            .iter()
            .any(|&(ax, val, disc)| ax == 0 && (val - 15.0).abs() < 0.2 && disc == Some(1)),
        "expected vertical down=+15.0 discrete=+1, got {:?}",
        wl_rec.axis_events
    );
    assert!(
        wl_rec
            .axis_events
            .iter()
            .all(|&(_, val, _)| val.abs() < 20.0),
        "wheel must NEVER be amplified 100x to 1500px: {:?}",
        wl_rec.axis_events
    );

    // 5) EIS backend with +20.0 wire -> 1.0 detent -> scroll_discrete(+120, -120), NOT 2400.
    let (ei_client, ei_server) = UnixStream::pair().unwrap();
    ei_server.set_nonblocking(true).unwrap();
    let ei_scrolls = Arc::new(Mutex::new(Vec::<(i32, i32)>::new()));
    let ei_scrolls_bg = Arc::clone(&ei_scrolls);
    let ei_srv = thread::spawn(move || {
        let ctx = eis::Context::new(ei_server).unwrap();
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
        seat.capability(1 << 0, "ei_pointer");
        seat.capability(1 << 4, "ei_scroll");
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
                        dev.name("scroll");
                        dev.device_type(eis::device::DeviceType::Virtual);
                        let p_rel: eis::Pointer = dev.interface(1);
                        let scroll: eis::Scroll = dev.interface(1);
                        dev.done();
                        dev.resumed(2);
                        let _ = ctx.flush();
                        _held_objects.push(Box::new((dev, p_rel, scroll)));
                    }
                    eis::Request::Scroll(_, eis::scroll::Request::ScrollDiscrete { x, y }) => {
                        ei_scrolls_bg.lock().unwrap().push((x, y));
                    }
                    _ => {}
                }
            }
        }
    });
    {
        let mut ei = EiInputClient::from_stream(ei_client, "wheel-test").unwrap();
        ei.pointer_scroll(
            PICO_WHEEL_UNITS_PER_DETENT / PICO_WHEEL_UNITS_PER_DETENT,
            PICO_WHEEL_UNITS_PER_DETENT / PICO_WHEEL_UNITS_PER_DETENT,
        )
        .unwrap();
    }
    ei_srv.join().unwrap();
    let got_ei = ei_scrolls.lock().unwrap();
    assert!(
        got_ei.contains(&(120, -120)),
        "EIS scroll_discrete must be 1 detent (+120, -120), got {:?}",
        *got_ei
    );
}

#[test]
fn desktop_input_motion_flood_never_drops_buttons_keys_or_release_all() {
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    #[derive(Clone, Debug, PartialEq)]
    enum GatedEvent {
        Abs(String, f32, f32),
        Rel(f32, f32),
        Button(u32, bool),
        Scroll(f32, f32),
        Key(u16, bool),
        ReleaseAll,
    }

    let gate_rx = Arc::new(Mutex::new(Some(gate_rx)));
    let log = Arc::new(Mutex::new(Vec::<GatedEvent>::new()));

    struct GatedMockBackend {
        gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
        log: Arc<Mutex<Vec<GatedEvent>>>,
    }
    impl DesktopInputBackend for GatedMockBackend {
        fn tier(&self) -> DesktopInputTier {
            DesktopInputTier::Custom
        }
        fn update_displays(&mut self, _: &[DisplayTargetGeometry]) {}
        fn motion_absolute(&mut self, id: &str, x: f32, y: f32) -> Result<(), String> {
            if let Some(rx) = self.gate_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(3));
            }
            self.log
                .lock()
                .unwrap()
                .push(GatedEvent::Abs(id.to_owned(), x, y));
            Ok(())
        }
        fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
            self.log.lock().unwrap().push(GatedEvent::Rel(dx, dy));
            Ok(())
        }
        fn pointer_button(&mut self, btn: u32, pressed: bool) -> Result<(), String> {
            self.log
                .lock()
                .unwrap()
                .push(GatedEvent::Button(btn, pressed));
            Ok(())
        }
        fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
            self.log.lock().unwrap().push(GatedEvent::Scroll(dx, dy));
            Ok(())
        }
        fn key(&mut self, key: u16, pressed: bool) -> Result<(), String> {
            self.log.lock().unwrap().push(GatedEvent::Key(key, pressed));
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), String> {
            self.log.lock().unwrap().push(GatedEvent::ReleaseAll);
            Ok(())
        }
    }

    let mut injector = DesktopInputInjector::with_backend(Box::new(GatedMockBackend {
        gate_rx,
        log: Arc::clone(&log),
    }));

    // Trigger first motion to block the worker thread on the gate.
    injector.handle_motion_event(&MotionEvent {
        display_id: "DP-1".to_owned(),
        action: MOTION_ACTION_HOVER_MOVE,
        norm_x: 0.01,
        norm_y: 0.01,
        axis_type: 0,
        axis_value: 0,
        hmd_timestamp_ms: 0,
        source_or_tool_type: 0,
    });
    thread::sleep(Duration::from_millis(20));

    // Flood 2,000 high-frequency hover moves while worker is blocked, then click, flood 2,000
    // drag moves, release button, press/release key, and call release_all_pressed().
    for i in 0..2000u32 {
        let f = (i as f32) / 2000.0;
        injector.handle_motion_event(&MotionEvent {
            display_id: "DP-1".to_owned(),
            action: MOTION_ACTION_HOVER_MOVE,
            norm_x: f,
            norm_y: f,
            axis_type: 0,
            axis_value: 0,
            hmd_timestamp_ms: 0,
            source_or_tool_type: 0,
        });
    }
    injector.handle_motion_event(&MotionEvent {
        display_id: "DP-1".to_owned(),
        action: MOTION_ACTION_HOVER_MOVE,
        norm_x: 0.75,
        norm_y: 0.25,
        axis_type: 0,
        axis_value: 0,
        hmd_timestamp_ms: 0,
        source_or_tool_type: 0,
    });
    injector.handle_input_device_event(&InputDeviceEvent::mouse_button(1, true));
    for i in 0..2000u32 {
        let f = (i as f32) / 2000.0;
        injector.handle_motion_event(&MotionEvent {
            display_id: "DP-1".to_owned(),
            action: MOTION_ACTION_HOVER_MOVE,
            norm_x: f,
            norm_y: 0.5,
            axis_type: 0,
            axis_value: 0,
            hmd_timestamp_ms: 0,
            source_or_tool_type: 0,
        });
    }
    injector.handle_motion_event(&MotionEvent {
        display_id: "DP-1".to_owned(),
        action: MOTION_ACTION_HOVER_MOVE,
        norm_x: 0.85,
        norm_y: 0.35,
        axis_type: 0,
        axis_value: 0,
        hmd_timestamp_ms: 0,
        source_or_tool_type: 0,
    });
    injector.handle_input_device_event(&InputDeviceEvent::mouse_button(1, false));
    injector.handle_input_device_event(&InputDeviceEvent::keyboard_uinput(KEY_A, true));
    injector.handle_input_device_event(&InputDeviceEvent::keyboard_uinput(KEY_A, false));
    injector.release_all_pressed();

    // Release gate and wait for all critical events to drain.
    let _ = gate_tx.send(());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let g = log.lock().unwrap();
        if g.contains(&GatedEvent::ReleaseAll) && g.contains(&GatedEvent::Key(KEY_A, false)) {
            break;
        }
        drop(g);
        thread::sleep(Duration::from_millis(5));
    }
    injector.shutdown();

    let events = log.lock().unwrap();
    let btn_down_pos = events
        .iter()
        .position(|e| *e == GatedEvent::Button(BTN_LEFT, true))
        .expect("BTN_LEFT press must never be dropped");
    let btn_up_pos = events
        .iter()
        .position(|e| *e == GatedEvent::Button(BTN_LEFT, false))
        .expect("BTN_LEFT release must never be dropped");
    assert!(btn_down_pos > 0);
    assert!(
        matches!(&events[btn_down_pos - 1], GatedEvent::Abs(_, x, y) if (*x - 0.75).abs() < 0.01 && (*y - 0.25).abs() < 0.01),
        "latest hover motion must flush right before button press: {:?}",
        &events[btn_down_pos.saturating_sub(2)..=btn_down_pos]
    );
    assert!(
        matches!(&events[btn_up_pos - 1], GatedEvent::Abs(_, x, y) if (*x - 0.85).abs() < 0.01 && (*y - 0.35).abs() < 0.01),
        "latest drag motion must flush right before button release: {:?}",
        &events[btn_up_pos.saturating_sub(2)..=btn_up_pos]
    );
    assert!(events.contains(&GatedEvent::Key(KEY_A, true)));
    assert!(events.contains(&GatedEvent::Key(KEY_A, false)));
    assert!(events.contains(&GatedEvent::ReleaseAll));
}

#[test]
fn desktop_input_hmd_keycode0_wheel_touchpad_and_side_buttons() {
    #[derive(Clone, Debug, PartialEq)]
    enum Op {
        Button(u32, bool),
        Scroll(f32, f32),
        Key(u16, bool),
    }

    struct RecordingBackend {
        ops: Arc<Mutex<Vec<Op>>>,
    }
    impl DesktopInputBackend for RecordingBackend {
        fn tier(&self) -> DesktopInputTier {
            DesktopInputTier::Custom
        }
        fn update_displays(&mut self, _: &[DisplayTargetGeometry]) {}
        fn motion_absolute(&mut self, _: &str, _: f32, _: f32) -> Result<(), String> {
            Ok(())
        }
        fn motion_relative(&mut self, _: f32, _: f32) -> Result<(), String> {
            Ok(())
        }
        fn pointer_button(&mut self, btn: u32, pressed: bool) -> Result<(), String> {
            self.ops.lock().unwrap().push(Op::Button(btn, pressed));
            Ok(())
        }
        fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
            self.ops.lock().unwrap().push(Op::Scroll(dx, dy));
            Ok(())
        }
        fn key(&mut self, key: u16, pressed: bool) -> Result<(), String> {
            self.ops.lock().unwrap().push(Op::Key(key, pressed));
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    let ops = Arc::new(Mutex::new(Vec::<Op>::new()));
    let mut injector = DesktopInputInjector::with_backend(Box::new(RecordingBackend {
        ops: Arc::clone(&ops),
    }));

    // 1) HMD -> PC mouse wheel (keycode = 0, relative.z = 0.0):
    //    val = +1.0 -> ceil(((1*10 + 29) / 13) * 30) / 120 = 90/120 = 0.75 detents.
    //    Horizontal sign is negated per official desktop receiver (hscroll = +1.0 -> dx = -0.75).
    injector.handle_input_device_event(&InputDeviceEvent::hmd_mouse_scroll(0.5, 0.5, 1.0, 1.0));
    injector.handle_input_device_event(&InputDeviceEvent::hmd_mouse_scroll(0.5, 0.5, -2.0, -2.0));

    // 2) HMD -> PC touchpad scroll (keycode = 0, relative.z = 1.0):
    //    dx = -abs.x / 120.0, dy = abs.y / 120.0.
    injector.handle_input_device_event(&InputDeviceEvent::hmd_touchpad_scroll(
        0.5, 0.5, 60.0, -120.0,
    ));

    // 3) Guards: keycode=0 with down=true, absolute=None, or zero/non-finite axes must NOT scroll.
    injector.handle_input_device_event(&InputDeviceEvent {
        device_type: InputDeviceType::Mouse.as_i32(),
        keycode: HMD_MOUSE_SCROLL_KEYCODE,
        down: true,
        relative: Some(Point2D {
            x: 0.5,
            y: 0.5,
            z: 0.0,
        }),
        absolute: Some(Point2D {
            x: 0.0,
            y: 1.0,
            z: 0.0,
        }),
    });
    injector.handle_input_device_event(&InputDeviceEvent::mouse_button(
        HMD_MOUSE_SCROLL_KEYCODE,
        false,
    ));
    injector.handle_input_device_event(&InputDeviceEvent::hmd_mouse_scroll(
        0.5,
        0.5,
        f32::NAN,
        0.0,
    ));

    // 4) HMD -> PC mouse side buttons (8 -> BTN_SIDE, 16 -> BTN_EXTRA) & Android/Windows Back/Forward keys.
    injector.handle_input_device_event(&InputDeviceEvent::mouse_button(MOUSE_BTN_SIDE, true));
    injector.handle_input_device_event(&InputDeviceEvent::mouse_button(MOUSE_BTN_SIDE, false));
    injector.handle_input_device_event(&InputDeviceEvent::mouse_button(MOUSE_BTN_EXTRA, true));
    injector.handle_input_device_event(&InputDeviceEvent::mouse_button(MOUSE_BTN_EXTRA, false));
    injector.handle_input_device_event(&InputDeviceEvent::keyboard_event(
        InputDeviceType::KeyboardAndroid,
        4,
        true,
    ));
    injector.handle_input_device_event(&InputDeviceEvent::keyboard_event(
        InputDeviceType::KeyboardAndroid,
        125,
        true,
    ));
    injector.handle_input_device_event(&InputDeviceEvent::keyboard_event(
        InputDeviceType::KeyboardWindows,
        0xA6,
        false,
    ));
    injector.handle_input_device_event(&InputDeviceEvent::keyboard_event(
        InputDeviceType::KeyboardWindows,
        0xA7,
        false,
    ));

    let deadline = Instant::now() + Duration::from_secs(2);
    while ops.lock().unwrap().len() < 11 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    injector.shutdown();

    let got = ops.lock().unwrap().clone();
    assert_eq!(got.len(), 11, "unexpected ops: {got:?}");
    match got[0] {
        Op::Scroll(dx, dy) => {
            assert!((dx + 0.75).abs() < 1e-4, "expected dx=-0.75, got {dx}");
            assert!((dy - 0.75).abs() < 1e-4, "expected dy=+0.75, got {dy}");
        }
        ref other => panic!("expected mouse wheel Scroll, got {other:?}"),
    }
    match got[1] {
        Op::Scroll(dx, dy) => {
            let expected = 114.0 / 120.0;
            assert!(
                (dx - expected).abs() < 1e-4,
                "expected dx=+{expected}, got {dx}"
            );
            assert!(
                (dy + expected).abs() < 1e-4,
                "expected dy=-{expected}, got {dy}"
            );
        }
        ref other => panic!("expected mouse wheel Scroll(2.0), got {other:?}"),
    }
    match got[2] {
        Op::Scroll(dx, dy) => {
            assert!(
                (dx + 0.5).abs() < 1e-4,
                "expected touchpad dx=-0.5, got {dx}"
            );
            assert!(
                (dy + 1.0).abs() < 1e-4,
                "expected touchpad dy=-1.0, got {dy}"
            );
        }
        ref other => panic!("expected touchpad Scroll, got {other:?}"),
    }
    assert_eq!(got[3], Op::Button(BTN_SIDE, true));
    assert_eq!(got[4], Op::Button(BTN_SIDE, false));
    assert_eq!(got[5], Op::Button(BTN_EXTRA, true));
    assert_eq!(got[6], Op::Button(BTN_EXTRA, false));
    assert_eq!(got[7], Op::Key(KEY_BACK, true));
    assert_eq!(got[8], Op::Key(KEY_FORWARD, true));
    assert_eq!(got[9], Op::Key(KEY_BACK, false));
    assert_eq!(got[10], Op::Key(KEY_FORWARD, false));

    let keymap = standard_us_evdev_xkb_keymap();
    assert!(keymap.contains("<I166> = 166;"));
    assert!(keymap.contains("<I167> = 167;"));
    assert!(keymap.contains("XF86Back"));
    assert!(keymap.contains("XF86Forward"));
}
