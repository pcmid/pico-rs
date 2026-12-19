use std::time::{Duration, Instant};

use pico_agent::host_input_capture::{
    CapturePhase, DisplayRect, EdgePushDetector, EvdevCaptureEngine, HostCaptureDeactivateReason,
    HostCursorPosition, HostInputCaptureCommand, HostInputCaptureEvent, OuterScreenEdge,
    SharedCursorPosition,
};
use pico_protocol::input::evdev::{
    BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, KEY_A, KEY_K, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTMETA, KEY_Q,
    KEY_RIGHTALT, KEY_RIGHTCTRL, KEY_SPACE,
};

use super::evdev_fakes::*;

// =============================================================================
// 3. State A Zero Grab + Outer-Edge Push, Seam Exclusion, Drag Guard & Cooldown
// =============================================================================

#[test]
fn evdev_state_a_zero_grab_and_outer_edge_push_detection_with_seam_and_drag_guards() {
    let cursor = SharedCursorPosition::new();
    let reg = FakeEvdevRegistry::default();
    let mouse = reg.add_device(make_mouse_info(
        "/dev/input/event1",
        "USB Optical Mouse",
        0x03,
        0x046d,
        0xc077,
        2001,
        false,
    ));

    let sink = VecEventSink::default();
    let mut engine =
        EvdevCaptureEngine::new(Box::new(FakeEvdevSystem { registry: reg }), cursor.clone());
    let t0 = Instant::now();
    engine.initial_scan(&sink);
    let _ = sink.drain();

    // Two-monitor L-shaped layout:
    // - primary "100": 1920x1080 at (0, 0)
    // - secondary "200": 2560x1440 at (1920, 0) -> shares internal seam along x=1920, y in [0, 1080),
    //   but y in [1080, 1440) on left edge of "200" is a TRUE outer boundary!
    engine.handle_command(
        HostInputCaptureCommand::UpdateDisplayLayout(vec![
            DisplayRect {
                display_id: "100".to_owned(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            DisplayRect {
                display_id: "200".to_owned(),
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
            },
        ]),
        t0,
        &sink,
    );
    engine.handle_command(
        HostInputCaptureCommand::ConfigureEdgePush { enabled: true },
        t0,
        &sink,
    );

    // Case 1: Internal seam on primary right edge (x=1919, y=540) -> MUST NEVER trigger!
    cursor.update(HostCursorPosition {
        display_id: "100".to_owned(),
        x: 1919,
        y: 540,
        output_width: 1920,
        output_height: 1080,
    });
    push_rel_syn(&mouse, 80, 0);
    engine.poll_all_devices(t0, &sink);
    assert_eq!(engine.phase(), CapturePhase::LocalDesktop);
    assert!(sink.drain().is_empty());
    assert!(mouse.lock().unwrap().grab_calls.is_empty());

    // Case 2: Internal seam on secondary left edge (x=0, y=540) -> MUST NEVER trigger!
    cursor.update(HostCursorPosition {
        display_id: "200".to_owned(),
        x: 0,
        y: 540,
        output_width: 2560,
        output_height: 1440,
    });
    push_rel_syn(&mouse, -80, 0);
    engine.poll_all_devices(t0 + Duration::from_millis(10), &sink);
    assert_eq!(engine.phase(), CapturePhase::LocalDesktop);
    assert!(sink.drain().is_empty());

    // Case 3: Outer left edge of primary (x=1, within <=2px tolerance) WITH mouse button pressed
    // (window drag / scrollbar drag) -> MUST NOT trigger!
    cursor.update(HostCursorPosition {
        display_id: "100".to_owned(),
        x: 1,
        y: 300,
        output_width: 1920,
        output_height: 1080,
    });
    push_key_syn(&mouse, BTN_LEFT as u16, true);
    push_rel_syn(&mouse, -64, 0);
    engine.poll_all_devices(t0 + Duration::from_millis(20), &sink);
    assert_eq!(engine.phase(), CapturePhase::LocalDesktop);
    assert!(sink.drain().is_empty());
    push_key_syn(&mouse, BTN_LEFT as u16, false);
    engine.poll_all_devices(t0 + Duration::from_millis(25), &sink);

    // Case 4: Pre-existing kernel EVIOCGKEY button held (press predated attach) -> MUST NOT trigger!
    mouse.lock().unwrap().pressed_keys.push(BTN_RIGHT as u16);
    push_rel_syn(&mouse, -64, 0);
    engine.poll_all_devices(t0 + Duration::from_millis(30), &sink);
    assert_eq!(engine.phase(), CapturePhase::LocalDesktop);
    assert!(sink.drain().is_empty());
    mouse.lock().unwrap().pressed_keys.clear();

    // Case 5: Inward pull resets accumulator; expired >200ms window resets accumulator
    push_rel_syn(&mouse, -30, 0);
    engine.poll_all_devices(t0 + Duration::from_millis(40), &sink);
    push_rel_syn(&mouse, 1, 0); // inward pull clears 30px
    engine.poll_all_devices(t0 + Duration::from_millis(45), &sink);
    push_rel_syn(&mouse, -30, 0); // only 30px (< 48px)
    engine.poll_all_devices(t0 + Duration::from_millis(50), &sink);
    assert_eq!(engine.phase(), CapturePhase::LocalDesktop);
    // Wait > 200ms -> window expires -> another 30px still < 48px
    push_rel_syn(&mouse, -30, 0);
    engine.poll_all_devices(t0 + Duration::from_millis(300), &sink);
    assert_eq!(engine.phase(), CapturePhase::LocalDesktop);
    assert!(
        mouse.lock().unwrap().grab_calls.is_empty(),
        "State A must perform ZERO EVIOCGRAB calls before threshold is met"
    );

    // Case 6: Sustained outward push >= 48px within 200ms on TRUE outer edge (below primary on "200" left edge, x=0, y=1300)
    cursor.update(HostCursorPosition {
        display_id: "200".to_owned(),
        x: 0,
        y: 1300,
        output_width: 2560,
        output_height: 1440,
    });
    push_rel_syn(&mouse, -24, 0);
    engine.poll_all_devices(t0 + Duration::from_millis(320), &sink);
    assert_eq!(engine.phase(), CapturePhase::LocalDesktop);
    push_rel_syn(&mouse, -26, 0); // total 50px >= 48px within 20ms!
    engine.poll_all_devices(t0 + Duration::from_millis(340), &sink);

    assert_eq!(engine.phase(), CapturePhase::Handshaking);
    assert!(engine.is_device_grabbed("/dev/input/event1"));
    let triggered = sink.drain();
    assert_eq!(triggered.len(), 1);
    match &triggered[0] {
        HostInputCaptureEvent::EdgePushTriggered(entry) => {
            assert_eq!(entry.display_id, "200");
            assert_eq!(entry.edge, OuterScreenEdge::Left);
            assert!((entry.norm_x - 0.0).abs() < 0.01);
            assert!((entry.norm_y - (1300.0 / 1439.0)).abs() < 0.01);
        }
        other => panic!("expected EdgePushTriggered, got {other:?}"),
    }

    // Case 7: Exit back to State A arms post-exit cooldown (400ms), blocking immediate re-entry!
    engine.handle_command(
        HostInputCaptureCommand::ExitPch {
            remote_initiated: false,
            reason: HostCaptureDeactivateReason::ModeDisabled,
        },
        t0 + Duration::from_millis(360),
        &sink,
    );
    let _ = sink.drain();
    assert_eq!(engine.phase(), CapturePhase::LocalDesktop);
    assert!(!engine.is_device_grabbed("/dev/input/event1"));

    push_rel_syn(&mouse, -60, 0);
    engine.poll_all_devices(t0 + Duration::from_millis(400), &sink);
    assert_eq!(
        engine.phase(),
        CapturePhase::LocalDesktop,
        "residual outward push within post-exit cooldown MUST NOT immediately re-enter"
    );
    // Pure EdgePushDetector sanity check past cooldown
    let mut detector = EdgePushDetector::default();
    detector.arm_cooldown_at(t0);
    let pos = HostCursorPosition {
        display_id: "100".to_owned(),
        x: 1919,
        y: 500,
        output_width: 1920,
        output_height: 1080,
    };
    assert!(
        detector
            .on_relative_motion(60, 0, Some(&pos), false, t0 + Duration::from_millis(100))
            .is_none()
    );
    assert!(
        detector
            .on_relative_motion(60, 0, Some(&pos), false, t0 + Duration::from_millis(500))
            .is_some()
    );
}

// =============================================================================
// 4. Deferred EVIOCGRAB When Button / Key Held at Transition Moment
// =============================================================================

#[test]
fn evdev_deferred_grab_waits_for_pressed_mouse_button_and_keyboard_key_release() {
    let reg = FakeEvdevRegistry::default();
    let mouse = reg.add_device(make_mouse_info(
        "/dev/input/event1",
        "Mouse",
        0x03,
        0x046d,
        0xc077,
        3001,
        false,
    ));
    let kbd = reg.add_device(make_kbd_info(
        "/dev/input/event2",
        "Keyboard",
        0x03,
        0x046d,
        0xc31c,
        3002,
    ));

    let sink = VecEventSink::default();
    let mut engine = EvdevCaptureEngine::new(
        Box::new(FakeEvdevSystem { registry: reg }),
        SharedCursorPosition::new(),
    );
    let now = Instant::now();
    engine.initial_scan(&sink);
    let _ = sink.drain();

    // Mouse BTN_LEFT is pressed on host right when State B activates -> MUST defer EVIOCGRAB(1)
    mouse.lock().unwrap().pressed_keys.push(BTN_LEFT as u16);
    engine.handle_command(
        HostInputCaptureCommand::EnterPch {
            keyboard_forward: false,
        },
        now,
        &sink,
    );
    assert!(
        !engine.is_device_grabbed("/dev/input/event1"),
        "mouse EVIOCGRAB(1) must defer while BTN_LEFT is held to prevent stuck host button"
    );

    // User releases BTN_LEFT -> immediately acquires EVIOCGRAB(1) WITHOUT leaking orphan release to headset!
    push_key_syn(&mouse, BTN_LEFT as u16, false);
    engine.poll_device("/dev/input/event1", now, &sink);
    assert!(engine.is_device_grabbed("/dev/input/event1"));
    assert!(
        sink.drain().is_empty(),
        "host-originated button release that completed deferred grab must not leak to headset"
    );

    // Keyboard KEY_SPACE is held when kbd_forward_on arrives -> MUST defer keyboard EVIOCGRAB(1)
    kbd.lock().unwrap().pressed_keys.push(KEY_SPACE);
    engine.handle_command(
        HostInputCaptureCommand::SetKeyboardForward(true),
        now,
        &sink,
    );
    assert!(
        !engine.is_device_grabbed("/dev/input/event2"),
        "keyboard EVIOCGRAB(1) must defer while KEY_SPACE is held to prevent stuck host key"
    );

    // User releases KEY_SPACE -> immediately acquires keyboard EVIOCGRAB(1) without leaking release!
    push_key_syn(&kbd, KEY_SPACE, false);
    engine.poll_device("/dev/input/event2", now, &sink);
    assert!(engine.is_device_grabbed("/dev/input/event2"));
    assert!(sink.drain().is_empty());

    // Subsequent KEY_A press/release forwards cleanly
    push_key_syn(&kbd, KEY_A, true);
    engine.poll_device("/dev/input/event2", now, &sink);
    let forwarded = sink.drain();
    assert_eq!(forwarded.len(), 1);
    assert!(matches!(
        &forwarded[0],
        HostInputCaptureEvent::InputDevice(ev)
            if ev.keycode == i32::from(KEY_A) && ev.down
    ));
}

// =============================================================================
// 5. Keyboard Focus Split (`kbd_forward_on/off`) & Kernel `Ctrl+Alt+K` Escape
// =============================================================================

#[test]
fn evdev_kbd_forward_split_and_ctrl_alt_k_kernel_escape_in_both_modes() {
    let reg = FakeEvdevRegistry::default();
    let mouse = reg.add_device(make_mouse_info(
        "/dev/input/event1",
        "Mouse",
        0x03,
        0x046d,
        0xc077,
        4001,
        false,
    ));
    let kbd = reg.add_device(make_kbd_info(
        "/dev/input/event2",
        "Keyboard",
        0x03,
        0x046d,
        0xc31c,
        4002,
    ));

    let sink = VecEventSink::default();
    let mut engine = EvdevCaptureEngine::new(
        Box::new(FakeEvdevSystem { registry: reg }),
        SharedCursorPosition::new(),
    );
    let now = Instant::now();
    engine.initial_scan(&sink);
    let _ = sink.drain();

    // 1) State B default (kbd_forward_on == false):
    //    mouse grabbed, keyboard ZERO EVIOCGRAB, regular keys + niri Mod+Q stay local!
    engine.handle_command(
        HostInputCaptureCommand::EnterPch {
            keyboard_forward: false,
        },
        now,
        &sink,
    );
    assert!(engine.is_device_grabbed("/dev/input/event1"));
    assert!(!engine.is_device_grabbed("/dev/input/event2"));
    assert!(kbd.lock().unwrap().grab_calls.is_empty());

    push_key_syn(&kbd, KEY_LEFTMETA, true);
    push_key_syn(&kbd, KEY_Q, true);
    push_key_syn(&kbd, KEY_Q, false);
    push_key_syn(&kbd, KEY_LEFTMETA, false);
    push_key_syn(&kbd, KEY_A, true);
    push_key_syn(&kbd, KEY_A, false);
    engine.poll_device("/dev/input/event2", now, &sink);
    assert!(
        sink.drain().is_empty(),
        "with kbd_forward_on=false, keyboard events must NOT be forwarded to headset"
    );

    // Hold a mouse button in State B, then press RIGHT Ctrl + RIGHT Alt + K on non-grabbed keyboard!
    push_key_syn(&mouse, BTN_MIDDLE as u16, true);
    engine.poll_device("/dev/input/event1", now, &sink);
    let _ = sink.drain();

    push_key_syn(&kbd, KEY_RIGHTCTRL, true);
    push_key_syn(&kbd, KEY_RIGHTALT, true);
    push_key_syn(&kbd, KEY_K, true);
    engine.poll_device("/dev/input/event2", now, &sink);

    assert_eq!(engine.phase(), CapturePhase::LocalDesktop);
    assert!(!engine.is_device_grabbed("/dev/input/event1"));
    assert!(!engine.is_device_grabbed("/dev/input/event2"));
    let exit_evs = sink.drain();
    assert_eq!(exit_evs.len(), 1);
    match &exit_evs[0] {
        HostInputCaptureEvent::Deactivated {
            reason,
            released_buttons,
            released_keys,
            emit_keyboard_reset,
            emit_pch_inactive,
        } => {
            assert_eq!(*reason, HostCaptureDeactivateReason::ShortcutToggle);
            assert_eq!(released_buttons.len(), 1, "held BTN_MIDDLE must be drained");
            assert!(released_keys.is_empty());
            assert!(*emit_keyboard_reset);
            assert!(*emit_pch_inactive);
        }
        other => panic!("expected Deactivated(ShortcutToggle), got {other:?}"),
    }
    push_key_syn(&kbd, KEY_K, false);
    push_key_syn(&kbd, KEY_RIGHTALT, false);
    push_key_syn(&kbd, KEY_RIGHTCTRL, false);
    push_key_syn(&mouse, BTN_MIDDLE as u16, false);
    engine.poll_all_devices(now, &sink);
    let _ = sink.drain();

    // 2) Re-enter State B -> kbd_forward_on -> hold KEY_A -> kbd_forward_off
    //    Keyboard grab releases immediately (mouse stays grabbed!) and KEY_A release is drained.
    engine.handle_command(
        HostInputCaptureCommand::EnterPch {
            keyboard_forward: false,
        },
        now,
        &sink,
    );
    engine.handle_command(
        HostInputCaptureCommand::SetKeyboardForward(true),
        now,
        &sink,
    );
    assert!(engine.is_device_grabbed("/dev/input/event1"));
    assert!(engine.is_device_grabbed("/dev/input/event2"));

    push_key_syn(&kbd, KEY_A, true);
    engine.poll_device("/dev/input/event2", now, &sink);
    let _ = sink.drain();

    engine.handle_command(
        HostInputCaptureCommand::SetKeyboardForward(false),
        now,
        &sink,
    );
    assert!(engine.is_device_grabbed("/dev/input/event1"));
    assert!(!engine.is_device_grabbed("/dev/input/event2"));
    let stopped = sink.drain();
    assert!(matches!(
        stopped.as_slice(),
        [HostInputCaptureEvent::KeyboardForwardStopped { released_keys }]
            if released_keys.len() == 1
                && released_keys[0].keycode == i32::from(KEY_A)
                && !released_keys[0].down
    ));
    push_key_syn(&kbd, KEY_A, false);
    engine.poll_device("/dev/input/event2", now, &sink);

    // 3) Re-enable kbd_forward_on -> press LEFT Ctrl + LEFT Alt + K while keyboard IS grabbed
    //    Must exit State B, ungrab BOTH mouse & keyboard, and drain forwarded LEFTCTRL + LEFTALT!
    engine.handle_command(
        HostInputCaptureCommand::SetKeyboardForward(true),
        now,
        &sink,
    );
    assert!(engine.is_device_grabbed("/dev/input/event2"));
    push_key_syn(&kbd, KEY_LEFTCTRL, true);
    push_key_syn(&kbd, KEY_LEFTALT, true);
    push_key_syn(&kbd, KEY_K, true);
    engine.poll_device("/dev/input/event2", now, &sink);

    assert_eq!(engine.phase(), CapturePhase::LocalDesktop);
    assert!(!engine.is_device_grabbed("/dev/input/event1"));
    assert!(!engine.is_device_grabbed("/dev/input/event2"));
    let evs = sink.drain();
    let deact = evs
        .iter()
        .find_map(|e| match e {
            HostInputCaptureEvent::Deactivated {
                reason,
                released_keys,
                emit_keyboard_reset,
                emit_pch_inactive,
                ..
            } => Some((
                *reason,
                released_keys.clone(),
                *emit_keyboard_reset,
                *emit_pch_inactive,
            )),
            _ => None,
        })
        .expect("Ctrl+Alt+K while kbd_forward_on=true must emit Deactivated");
    assert_eq!(deact.0, HostCaptureDeactivateReason::ShortcutToggle);
    assert!(deact.2 && deact.3);
    let drained_codes: Vec<i32> = deact.1.iter().map(|e| e.keycode).collect();
    assert!(drained_codes.contains(&i32::from(KEY_LEFTCTRL)));
    assert!(drained_codes.contains(&i32::from(KEY_LEFTALT)));
    assert!(!drained_codes.contains(&i32::from(KEY_K)));
}
