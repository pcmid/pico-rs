use std::collections::BTreeSet;
use std::time::Instant;

use pico_agent::desktop_input::{
    SELF_UINPUT_NAME, SELF_UINPUT_PRODUCT, SELF_UINPUT_VENDOR, register_self_uinput_inode,
    unregister_self_uinput_inode,
};
use pico_agent::host_input_capture::{
    EV_KEY, EV_REL, EV_SYN, EvdevCaptureEngine, EvdevHotplugEvent, HostInputCaptureCommand,
    HostInputCaptureEvent, REL_HWHEEL, REL_HWHEEL_HI_RES, REL_WHEEL, REL_WHEEL_HI_RES, REL_X,
    REL_Y, RawEvdevEvent, SYN_REPORT, SharedCursorPosition, classify_evdev_capabilities,
    is_self_virtual_device,
};
use pico_protocol::input::evdev::{
    BTN_BACK, BTN_EXTRA, BTN_FORWARD, BTN_LEFT, BTN_SIDE, KEY_A, KEY_ENTER, KEY_K, KEY_LEFTALT,
    KEY_LEFTCTRL,
};
use pico_protocol::input::{
    PCH_MOUSE_BTN_BACK, PCH_MOUSE_BTN_FORWARD, PICO_WHEEL_UNITS_PER_DETENT,
};
use pico_protocol::messages::{InputDeviceType, MOUSE_MOVE_KEYCODE, MOUSE_WHEEL_KEYCODE};

use super::evdev_fakes::*;

// =============================================================================
// 1. Self Virtual Device Exclusion (`(st_dev, st_ino)` + `0x2d40:0x0001` + name)
// =============================================================================

#[test]
fn evdev_self_virtual_device_exclusion_by_inode_vendor_product_and_name() {
    let empty_inodes = BTreeSet::new();
    let inode_set = BTreeSet::from([(7, 9003)]);
    // 1) Matched by vendor/product 0x2d40:0x0001
    let by_vp = make_mouse_info(
        "/dev/input/event90",
        "generic renamed uinput",
        0x06,
        SELF_UINPUT_VENDOR,
        SELF_UINPUT_PRODUCT,
        9001,
        false,
    );
    assert!(is_self_virtual_device(&by_vp, &empty_inodes));

    // 2) Matched by device name "pico-rs virtual input"
    let by_name = make_mouse_info(
        "/dev/input/event91",
        SELF_UINPUT_NAME,
        0x06,
        0x1111,
        0x2222,
        9002,
        false,
    );
    assert!(is_self_virtual_device(&by_name, &empty_inodes));

    // 3) Matched strictly by `(st_dev, st_ino)` even with unrelated vendor/product/name
    let by_inode = make_mouse_info(
        "/dev/input/event92",
        "unrecognized virtual node",
        0x06,
        0x3333,
        0x4444,
        9003,
        false,
    );
    assert!(!is_self_virtual_device(&by_inode, &empty_inodes));
    assert!(is_self_virtual_device(&by_inode, &inode_set));

    // 4) Runtime global registry register/unregister + extra_excluded_inodes roundtrip prevents loopbacks
    register_self_uinput_inode(7, 9003);
    let reg = FakeEvdevRegistry::default();
    reg.add_device(by_vp.clone());
    reg.add_device(by_name.clone());
    reg.add_device(by_inode.clone());
    let by_extra_inode = make_mouse_info(
        "/dev/input/event93",
        "extra excluded self node",
        0x06,
        0x5555,
        0x6666,
        9099,
        false,
    );
    reg.add_device(by_extra_inode);
    reg.exclude_inode(7, 9099);
    // keyd virtual devices (`BUS_VIRTUAL = 0x06`, `0fac:1ade` & `0fac:0ade`) MUST NOT be excluded!
    let keyd_ptr = make_mouse_info(
        "/dev/input/event21",
        "keyd virtual pointer",
        0x06,
        0x0fac,
        0x1ade,
        9021,
        false,
    );
    let keyd_kbd = make_kbd_info(
        "/dev/input/event20",
        "keyd virtual keyboard",
        0x06,
        0x0fac,
        0x0ade,
        9020,
    );
    reg.add_device(keyd_ptr);
    reg.add_device(keyd_kbd);

    let sink = VecEventSink::default();
    let mut engine = EvdevCaptureEngine::new(
        Box::new(FakeEvdevSystem {
            registry: reg.clone(),
        }),
        SharedCursorPosition::new(),
    );
    engine.initial_scan(&sink);

    assert!(!engine.has_device("/dev/input/event90"));
    assert!(!engine.has_device("/dev/input/event91"));
    assert!(!engine.has_device("/dev/input/event92"));
    assert!(engine.has_device("/dev/input/event21"));
    assert!(engine.has_device("/dev/input/event20"));
    assert_eq!(engine.device_count(), 2);

    unregister_self_uinput_inode(7, 9003);
}

// =============================================================================
// 2. Capability Classification, `keyd` `-EBUSY` Skip, Hotplug, ENODEV & Hi-Res Wheel
// =============================================================================

#[test]
fn evdev_capability_classification_and_keyd_ebusy_hotplug_hi_res_wheel() {
    // 1) Pure EVIOCGBIT capability classification checks
    let mut mouse_ev = [0u8; 4];
    let mut mouse_rel = [0u8; 2];
    let mut mouse_key = [0u8; 96];
    set_bit(&mut mouse_ev, EV_REL as usize);
    set_bit(&mut mouse_ev, EV_KEY as usize);
    set_bit(&mut mouse_rel, REL_X as usize);
    set_bit(&mut mouse_rel, REL_Y as usize);
    set_bit(&mut mouse_rel, REL_WHEEL as usize);
    set_bit(&mut mouse_rel, REL_WHEEL_HI_RES as usize);
    set_bit(&mut mouse_key, BTN_LEFT as usize);
    let (is_mouse, is_kbd, hi_res_v, _) =
        classify_evdev_capabilities(&mouse_ev, &mouse_key, &mouse_rel);
    assert!(is_mouse);
    assert!(!is_kbd);
    assert!(hi_res_v);

    let mut kbd_ev = [0u8; 4];
    let kbd_rel = [0u8; 2];
    let mut kbd_key = [0u8; 96];
    set_bit(&mut kbd_ev, EV_KEY as usize);
    for k in [KEY_A, KEY_K, KEY_ENTER, KEY_LEFTCTRL, KEY_LEFTALT] {
        set_bit(&mut kbd_key, k as usize);
    }
    let (kbd_is_mouse, kbd_is_kbd, _, _) = classify_evdev_capabilities(&kbd_ev, &kbd_key, &kbd_rel);
    assert!(!kbd_is_mouse);
    assert!(kbd_is_kbd);

    // Power button / consumer control device with only KEY_POWER (116) -> neither mouse nor keyboard!
    let mut pwr_ev = [0u8; 4];
    let mut pwr_key = [0u8; 96];
    set_bit(&mut pwr_ev, EV_KEY as usize);
    set_bit(&mut pwr_key, 116);
    let (pwr_is_mouse, pwr_is_kbd, _, _) = classify_evdev_capabilities(&pwr_ev, &pwr_key, &kbd_rel);
    assert!(!pwr_is_mouse && !pwr_is_kbd);

    // 2) keyd coexistence: physical G502 grabbed by keyd returns EBUSY on EVIOCGRAB(1);
    //    keyd virtual pointer (0fac:1ade) & keyd virtual keyboard (0fac:0ade) bind cleanly.
    let reg = FakeEvdevRegistry::default();
    let phys_g502 = reg.add_device(make_mouse_info(
        "/dev/input/event19",
        "Logitech G502 HERO Gaming Mouse",
        0x03,
        0x046d,
        0xc08b,
        1019,
        true,
    ));
    phys_g502.lock().unwrap().busy_on_grab = true;
    let keyd_ptr = reg.add_device(make_mouse_info(
        "/dev/input/event21",
        "keyd virtual pointer",
        0x06,
        0x0fac,
        0x1ade,
        1021,
        false,
    ));
    let keyd_kbd = reg.add_device(make_kbd_info(
        "/dev/input/event20",
        "keyd virtual keyboard",
        0x06,
        0x0fac,
        0x0ade,
        1020,
    ));

    let sink = VecEventSink::default();
    let mut engine = EvdevCaptureEngine::new(
        Box::new(FakeEvdevSystem {
            registry: reg.clone(),
        }),
        SharedCursorPosition::new(),
    );
    let now = Instant::now();
    engine.initial_scan(&sink);

    // State A: ZERO EVIOCGRAB calls on any device!
    assert!(phys_g502.lock().unwrap().grab_calls.is_empty());
    assert!(keyd_ptr.lock().unwrap().grab_calls.is_empty());
    assert!(keyd_kbd.lock().unwrap().grab_calls.is_empty());
    assert!(
        sink.drain()
            .iter()
            .any(|e| matches!(e, HostInputCaptureEvent::BackendReady { .. }))
    );

    // Enter State B (kbd_forward_on = false):
    // - phys_g502 returns Busy -> silently skipped (NOT grabbed, zero error, zero duplicate events)
    // - keyd_ptr -> grabbed
    // - keyd_kbd -> ZERO grab attempts while kbd_forward_on == false!
    engine.handle_command(
        HostInputCaptureCommand::EnterPch {
            keyboard_forward: false,
        },
        now,
        &sink,
    );
    assert!(!engine.is_device_grabbed("/dev/input/event19"));
    assert!(engine.is_device_grabbed("/dev/input/event21"));
    assert!(!engine.is_device_grabbed("/dev/input/event20"));
    assert!(keyd_kbd.lock().unwrap().grab_calls.is_empty());

    // Motion on skipped-busy physical G502 produces ZERO duplicate events; motion on keyd_ptr forwards!
    push_rel_syn(&phys_g502, 50, 50);
    push_rel_syn(&keyd_ptr, 12, -8);
    engine.poll_all_devices(now, &sink);
    let evs = sink.drain();
    assert_eq!(evs.len(), 1);
    assert!(matches!(
        &evs[0],
        HostInputCaptureEvent::InputDevice(ev)
            if ev.keycode == MOUSE_MOVE_KEYCODE
                && ev.relative.is_some_and(|r| (r.x - 12.0).abs() < 0.01 && (r.y + 8.0).abs() < 0.01)
    ));

    // 3) Hotplug a new USB dongle mouse that emits BOTH REL_WHEEL and REL_WHEEL_HI_RES in one SYN frame!
    let dongle_mouse = reg.add_device(make_mouse_info(
        "/dev/input/event3",
        "RDMCTMZT Wireless 2.4G Dongle Mouse",
        0x03,
        0x3554,
        0xf58e,
        1003,
        true,
    ));
    engine.handle_hotplug(
        EvdevHotplugEvent::AddedOrChanged("/dev/input/event3".to_owned()),
        &sink,
    );
    assert!(
        engine.is_device_grabbed("/dev/input/event3"),
        "hotplugged mouse during State B must immediately be grabbed"
    );

    // Emit BOTH REL_WHEEL(+1) and REL_WHEEL_HI_RES(+120) plus horizontal REL_HWHEEL(-1) + REL_HWHEEL_HI_RES(-120)
    // in a single SYN_REPORT frame -> MUST coalesce into ONE detent (+20.0, -20.0), NEVER double!
    {
        let mut g = dongle_mouse.lock().unwrap();
        g.pending_events.push_back(RawEvdevEvent {
            type_: EV_REL,
            code: REL_WHEEL,
            value: 1,
        });
        g.pending_events.push_back(RawEvdevEvent {
            type_: EV_REL,
            code: REL_WHEEL_HI_RES,
            value: 120,
        });
        g.pending_events.push_back(RawEvdevEvent {
            type_: EV_REL,
            code: REL_HWHEEL,
            value: -1,
        });
        g.pending_events.push_back(RawEvdevEvent {
            type_: EV_REL,
            code: REL_HWHEEL_HI_RES,
            value: -120,
        });
        g.pending_events.push_back(RawEvdevEvent {
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        });
    }
    engine.poll_device("/dev/input/event3", now, &sink);
    let wheel_evs = sink.drain();
    assert_eq!(wheel_evs.len(), 1);
    match &wheel_evs[0] {
        HostInputCaptureEvent::InputDevice(ev) => {
            assert_eq!(ev.device_type, InputDeviceType::Mouse.as_i32());
            assert_eq!(ev.keycode, MOUSE_WHEEL_KEYCODE);
            let rel = ev.relative.expect("wheel relative vector");
            assert!(
                (rel.x + PICO_WHEEL_UNITS_PER_DETENT).abs() < 0.01,
                "expected -{}, got {}",
                PICO_WHEEL_UNITS_PER_DETENT,
                rel.x
            );
            assert!(
                (rel.y - PICO_WHEEL_UNITS_PER_DETENT).abs() < 0.01,
                "expected +{}, got {}",
                PICO_WHEEL_UNITS_PER_DETENT,
                rel.y
            );
        }
        other => panic!("expected coalesced wheel InputDeviceEvent, got {other:?}"),
    }

    // Standard REL_WHEEL-only device (keyd virtual pointer) emits +20.0 for REL_WHEEL = +1
    // and maps side buttons BTN_SIDE/BTN_BACK -> 3 (Back), BTN_EXTRA/BTN_FORWARD -> 4 (Forward).
    {
        let mut g = keyd_ptr.lock().unwrap();
        g.pending_events.push_back(RawEvdevEvent {
            type_: EV_REL,
            code: REL_WHEEL,
            value: 1,
        });
        g.pending_events.push_back(RawEvdevEvent {
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        });
        for &(code, val) in &[
            (BTN_SIDE as u16, 1),
            (BTN_SIDE as u16, 0),
            (BTN_EXTRA as u16, 1),
            (BTN_EXTRA as u16, 0),
            (BTN_BACK as u16, 1),
            (BTN_BACK as u16, 0),
            (BTN_FORWARD as u16, 1),
            (BTN_FORWARD as u16, 0),
        ] {
            g.pending_events.push_back(RawEvdevEvent {
                type_: EV_KEY,
                code,
                value: val,
            });
            g.pending_events.push_back(RawEvdevEvent {
                type_: EV_SYN,
                code: SYN_REPORT,
                value: 0,
            });
        }
    }
    engine.poll_device("/dev/input/event21", now, &sink);
    let std_evs = sink.drain();
    assert_eq!(std_evs.len(), 9);
    assert!(matches!(
        &std_evs[0],
        HostInputCaptureEvent::InputDevice(ev)
            if ev.keycode == MOUSE_WHEEL_KEYCODE
                && ev.relative.is_some_and(|r| (r.y - PICO_WHEEL_UNITS_PER_DETENT).abs() < 0.01)
    ));
    let side_btns: Vec<(i32, bool)> = std_evs[1..]
        .iter()
        .map(|e| match e {
            HostInputCaptureEvent::InputDevice(ev) => (ev.keycode, ev.down),
            other => panic!("expected side button InputDeviceEvent, got {other:?}"),
        })
        .collect();
    assert_eq!(
        side_btns,
        vec![
            (PCH_MOUSE_BTN_BACK, true),
            (PCH_MOUSE_BTN_BACK, false),
            (PCH_MOUSE_BTN_FORWARD, true),
            (PCH_MOUSE_BTN_FORWARD, false),
            (PCH_MOUSE_BTN_BACK, true),
            (PCH_MOUSE_BTN_BACK, false),
            (PCH_MOUSE_BTN_FORWARD, true),
            (PCH_MOUSE_BTN_FORWARD, false),
        ]
    );

    // 4) ENODEV on read cleanly unloads disconnected device; IN_DELETE releases grab on removed device
    dongle_mouse.lock().unwrap().disconnect_on_read = true;
    engine.poll_device("/dev/input/event3", now, &sink);
    assert!(!engine.has_device("/dev/input/event3"));

    engine.handle_hotplug(
        EvdevHotplugEvent::Removed("/dev/input/event21".to_owned()),
        &sink,
    );
    assert!(!engine.has_device("/dev/input/event21"));
    assert!(!keyd_ptr.lock().unwrap().grabbed);
}
