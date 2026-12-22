use std::time::{Duration, Instant};

use pico_agent::host_input_capture::{
    EvdevCaptureEngine, HostInputCaptureCommand, HostInputCaptureEvent, SharedCursorPosition,
    probe_evdev_input_capture_with_system,
};
use pico_ipc::control::DesktopPortalCapabilities;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::input::PICO_WHEEL_UNITS_PER_DETENT;
use pico_protocol::input::evdev::KEY_A;
use pico_protocol::messages::{
    DynamicCommandEvent, InputDeviceEvent, MOTION_ACTION_HOVER_ENTER, MOTION_ACTION_SCROLL,
    MOUSE_WHEEL_KEYCODE, MotionEvent, PchActiveEvent, XrShellInputButtonEvent,
};
use prost::Message as _;

use super::daemon_harness::*;
use super::evdev_fakes::*;

// =============================================================================
// 8. State B + `in_desktop_window` Scroll Anti-Drop & Anti-Double-Scroll
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_core_state_b_scroll_anti_drop_and_anti_double_scroll_coordination() {
    let (mut core, mut peer, _cap_state, _cap_rx, desktop_ops) =
        make_authorized_core("scroll-coord", false, false).await;
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;
    desktop_ops.lock().unwrap().clear();

    // Case 1: Outside desktop window (`in_desktop_window == false`):
    // physical wheel goes ONLY to headset (0 local desktop injection).
    core.handle_host_input_capture_event(HostInputCaptureEvent::InputDevice(
        InputDeviceEvent::mouse_scroll(0.0, PICO_WHEEL_UNITS_PER_DETENT),
    ));
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !desktop_ops
            .lock()
            .unwrap()
            .iter()
            .any(|op| matches!(op, DesktopOp::Scroll(_, _))),
        "wheel outside desktop window must NOT inject into local DesktopInputInjector"
    );
    assert!(
        peer.drain_ch1(Duration::from_millis(100))
            .await
            .iter()
            .any(|e| matches!(
                e,
                Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)) if ev.keycode == MOUSE_WHEEL_KEYCODE
            ))
    );

    // Case 2: Inside desktop window (`XRShellInputButton(99, true)` + `HOVER_ENTER`),
    // L6 对齐官方单向滚轮链路：PC 捕获到滚轮后只转发给头显，绝不在本机预先双写或 120ms 猜去重。
    peer.send_auth(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 100,
            source_type: 99,
            button_id: 0,
            active: true,
        }),
    );
    peer.send_auth(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 105,
            display_id: "123456789".to_owned(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_HOVER_ENTER,
            norm_x: 0.5,
            norm_y: 0.5,
            axis_type: 0,
            axis_value: 0,
        }),
    );
    desktop_ops.lock().unwrap().clear();

    core.handle_host_input_capture_event(HostInputCaptureEvent::InputDevice(
        InputDeviceEvent::mouse_scroll(0.0, PICO_WHEEL_UNITS_PER_DETENT),
    ));
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !desktop_ops
            .lock()
            .unwrap()
            .iter()
            .any(|op| matches!(op, DesktopOp::Scroll(_, _))),
        "PCH wheel inside desktop window must only forward to headset without local double-write"
    );
    assert!(
        peer.drain_ch1(Duration::from_millis(100))
            .await
            .iter()
            .any(|e| matches!(
                e,
                Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)) if ev.keycode == MOUSE_WHEEL_KEYCODE
            ))
    );

    // Case 3: Headset reflects that notch back as MotionEvent(MOTION_ACTION_SCROLL, +1):
    // injected cleanly once without any 120ms suppression window eating the notch.
    peer.send_auth(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 115,
            display_id: "123456789".to_owned(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_SCROLL,
            norm_x: 0.5,
            norm_y: 0.5,
            axis_type: pico_protocol::input::MOTION_AXIS_VSCROLL,
            axis_value: 1,
        }),
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    {
        let scrolls: Vec<_> = desktop_ops
            .lock()
            .unwrap()
            .iter()
            .filter(|op| matches!(op, DesktopOp::Scroll(_, _)))
            .cloned()
            .collect();
        assert_eq!(
            scrolls,
            vec![DesktopOp::Scroll(0, 100)],
            "reflected MotionEvent(SCROLL) must inject exactly once without double-scroll or suppression"
        );
    }

    // Second notch in opposite direction: still strictly single-path (PC -> HMD -> reflected inject).
    desktop_ops.lock().unwrap().clear();
    core.handle_host_input_capture_event(HostInputCaptureEvent::InputDevice(
        InputDeviceEvent::mouse_scroll(0.0, -PICO_WHEEL_UNITS_PER_DETENT),
    ));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !desktop_ops
            .lock()
            .unwrap()
            .iter()
            .any(|op| matches!(op, DesktopOp::Scroll(_, _))),
        "physical wheel must never pre-inject locally"
    );
    peer.send_auth(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 140,
            display_id: "123456789".to_owned(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_SCROLL,
            norm_x: 0.5,
            norm_y: 0.5,
            axis_type: pico_protocol::input::MOTION_AXIS_VSCROLL,
            axis_value: -1,
        }),
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    {
        let scrolls: Vec<_> = desktop_ops
            .lock()
            .unwrap()
            .iter()
            .filter(|op| matches!(op, DesktopOp::Scroll(_, _)))
            .cloned()
            .collect();
        assert_eq!(scrolls, vec![DesktopOp::Scroll(0, -100)]);
    }

    // Case 4: Fresh State B session where headset reflects HMD -> PC InputDeviceEvent(WHEEL)
    let (mut core2, mut peer2, _cs2, _crx2, ops2) =
        make_authorized_core("scroll-coord-idev", false, false).await;
    let _ = peer2.drain_ch1(Duration::from_millis(80)).await;
    peer2.send_auth(
        &mut core2,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    peer2.send_auth(
        &mut core2,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 200,
            source_type: 99,
            button_id: 0,
            active: true,
        }),
    );
    ops2.lock().unwrap().clear();
    core2.handle_host_input_capture_event(HostInputCaptureEvent::InputDevice(
        InputDeviceEvent::mouse_scroll(0.0, -PICO_WHEEL_UNITS_PER_DETENT),
    ));
    peer2.send_auth(
        &mut core2,
        AuthCh1Event::InputDevice(InputDeviceEvent::mouse_scroll(
            0.0,
            -PICO_WHEEL_UNITS_PER_DETENT,
        )),
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    let count2 = ops2
        .lock()
        .unwrap()
        .iter()
        .filter(|op| matches!(op, DesktopOp::Scroll(_, _)))
        .count();
    assert_eq!(
        count2, 1,
        "reflected InputDeviceEvent(WHEEL) must inject exactly once with no local pre-injection"
    );

    // Case 5: Official headset HMD -> PC InputDeviceEvent(keycode=0) mouse wheel & touchpad scroll
    ops2.lock().unwrap().clear();
    peer2.send_auth(
        &mut core2,
        AuthCh1Event::InputDevice(InputDeviceEvent::hmd_mouse_scroll(0.5, 0.5, 0.0, -1.0)),
    );
    peer2.send_auth(
        &mut core2,
        AuthCh1Event::InputDevice(InputDeviceEvent::hmd_touchpad_scroll(0.5, 0.5, 60.0, 120.0)),
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    let reflected_scrolls: Vec<_> = ops2
        .lock()
        .unwrap()
        .iter()
        .filter(|op| matches!(op, DesktopOp::Scroll(_, _)))
        .cloned()
        .collect();
    assert_eq!(
        reflected_scrolls,
        vec![DesktopOp::Scroll(0, -75), DesktopOp::Scroll(-50, 100)],
        "reflected HMD keycode=0 mouse wheel (-0.75) and touchpad (-0.5, +1.0) must inject cleanly"
    );
}

// =============================================================================
// 9. `kbd_forward_on` / `kbd_forward_off` & Exact 4-Byte `22 00 2a 00` Reset Frame
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_core_kbd_forward_on_off_focus_split_and_4byte_keyboard_reset() {
    let (mut core, mut peer, cap_state, cap_rx, _desktop_ops) =
        make_authorized_core("kbd-focus-4b", false, false).await;
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;

    // Enter State B -> kbd_forward is FALSE by default!
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(cap_state.lock().unwrap().pch_active);
    assert!(!cap_state.lock().unwrap().kbd_forward);
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;

    // Headset focuses a text box -> DynamicCommand("kbd_forward_on")
    peer.send_auth(
        &mut core,
        AuthCh1Event::DynamicCommand(DynamicCommandEvent {
            command: "kbd_forward_on".to_owned(),
        }),
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(cap_state.lock().unwrap().kbd_forward);
    cap_state.lock().unwrap().held_keys.push(KEY_A);

    // Headset unfocuses text box -> DynamicCommand("kbd_forward_off"):
    // keyboard ungrabs immediately (mouse remains grabbed!), held KEY_A drains, and exact 4-byte
    // `22 00 2a 00` keyboard_reset frame is sent!
    peer.send_auth(
        &mut core,
        AuthCh1Event::DynamicCommand(DynamicCommandEvent {
            command: "kbd_forward_off".to_owned(),
        }),
    );
    pump_cap_rx(&mut core, &cap_rx, Duration::from_millis(150)).await;
    assert!(cap_state.lock().unwrap().pch_active);
    assert!(!cap_state.lock().unwrap().kbd_forward);

    let mut sent = Vec::new();
    let dl = Instant::now() + Duration::from_secs(1);
    while sent.len() < 2 && Instant::now() < dl {
        sent.extend(peer.drain_ch1(Duration::from_millis(50)).await);
    }
    let mut saw_key_release = false;
    let mut saw_4byte_reset = false;
    for env in sent {
        if let Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)) = env {
            if ev.keycode == i32::from(KEY_A) && !ev.down {
                saw_key_release = true;
            }
            if ev == InputDeviceEvent::keyboard_reset() {
                let wire_bytes = ev.encode_to_vec();
                assert_eq!(
                    wire_bytes,
                    vec![0x22, 0x00, 0x2a, 0x00],
                    "keyboard_reset wire payload must match official 4-byte `22 00 2a 00`"
                );
                saw_4byte_reset = true;
            }
        }
    }
    assert!(saw_key_release, "held KEY_A must drain on kbd_forward_off");
    assert!(
        saw_4byte_reset,
        "4-byte keyboard_reset (22 00 2a 00) must be sent on kbd_forward_off"
    );
}

// =============================================================================
// 10. No `/dev/input` Permission Handling & Drop Grab Release Safety
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_evdev_permission_probe_rejects_pch_and_drop_releases_all_grabs() {
    // 1) All /dev/input/event* return EACCES -> capability probe is false
    let reg_eacces = FakeEvdevRegistry::default();
    reg_eacces.add_error_device("/dev/input/event0", libc::EACCES);
    reg_eacces.add_error_device("/dev/input/event1", libc::EACCES);
    let mut sys = FakeEvdevSystem {
        registry: reg_eacces,
    };
    assert!(!probe_evdev_input_capture_with_system(&mut sys));
    let dp_no_perm = DesktopPortalCapabilities {
        evdev_input_capture: false,
        ..Default::default()
    };
    assert!(!dp_no_perm.supports_host_input_capture());

    // 2) When BackendUnavailable arrives, DaemonCore refuses headset PCHActiveEvent(true) with false
    let (mut core, mut peer, _cap_state, _cap_rx, _ops) =
        make_authorized_core("no-perm-reject", false, false).await;
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;
    core.handle_host_input_capture_event(HostInputCaptureEvent::BackendUnavailable {
        reason: "no readable /dev/input/event* devices (EACCES)".to_owned(),
    });
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    assert!(!core.is_pch_control_engaged());
    let frames = peer.drain_ch1(Duration::from_millis(150)).await;
    assert!(frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent {
            active: false,
            ..
        }))
    )));

    // 3) Dropping EvdevCaptureEngine while grabbed MUST release every EVIOCGRAB(0)
    let reg_drop = FakeEvdevRegistry::default();
    let m = reg_drop.add_device(make_mouse_info(
        "/dev/input/event5",
        "Drop Mouse",
        0x03,
        0x046d,
        0xc077,
        5005,
        false,
    ));
    let k = reg_drop.add_device(make_kbd_info(
        "/dev/input/event6",
        "Drop Kbd",
        0x03,
        0x046d,
        0xc31c,
        5006,
    ));
    {
        let sink = VecEventSink::default();
        let mut engine = EvdevCaptureEngine::new(
            Box::new(FakeEvdevSystem { registry: reg_drop }),
            SharedCursorPosition::new(),
        );
        let now = Instant::now();
        engine.initial_scan(&sink);
        engine.handle_command(
            HostInputCaptureCommand::EnterPch {
                keyboard_forward: true,
            },
            now,
            &sink,
        );
        assert!(m.lock().unwrap().grabbed);
        assert!(k.lock().unwrap().grabbed);
        // engine drops here without explicit ExitPch!
    }
    assert!(
        !m.lock().unwrap().grabbed,
        "Dropping EvdevCaptureEngine must release mouse EVIOCGRAB(0)"
    );
    assert!(
        !k.lock().unwrap().grabbed,
        "Dropping EvdevCaptureEngine must release keyboard EVIOCGRAB(0)"
    );
}
