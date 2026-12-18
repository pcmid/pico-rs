//! Stage B regression suite: Scheme B pure Linux `evdev` on-demand host input capture +
//! official `S09` unified 3D cursor 90Hz desktop reflection lifecycle.
//!
//! ISOLATION GUARANTEE:
//! Every test in this file uses an injectable in-memory `EvdevSystem` / `EvdevDeviceHandle`
//! or `CustomHostCaptureBackend`. It NEVER opens or calls `EVIOCGRAB` on any real host
//! `/dev/input/event*` node, and passes 100% deterministically in sandboxes without `input`
//! group permissions.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::unix::io::RawFd;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pico_agent::capabilities::{
    PhysicalDisplayInfo, WaylandOutputInfo, encode_wl_message, encode_wl_string,
    probe_physical_displays_from,
};
use pico_agent::connection_slot::ConnId;
use pico_agent::daemon_core::DaemonCore;
use pico_agent::desktop_input::{
    DesktopInputBackend, DesktopInputInjector, DesktopInputTier, DisplayTargetGeometry,
    SELF_UINPUT_NAME, SELF_UINPUT_PRODUCT, SELF_UINPUT_VENDOR, register_self_uinput_inode,
    unregister_self_uinput_inode,
};
use pico_agent::host_input_capture::{
    CapturePhase, CustomHostCaptureBackend, DisplayRect, EV_KEY, EV_REL, EV_SYN, EdgeEntryInfo,
    EdgePushDetector, EvdevCaptureEngine, EvdevDeviceHandle, EvdevDeviceInfo, EvdevGrabResult,
    EvdevHotplugEvent, EvdevInputId, EvdevSystem, HostCaptureDeactivateReason, HostCursorPosition,
    HostInputCapture, HostInputCaptureCommand, HostInputCaptureEvent, HostInputCaptureTier,
    HostInputEventSink, OuterScreenEdge, REL_HWHEEL, REL_HWHEEL_HI_RES, REL_WHEEL,
    REL_WHEEL_HI_RES, REL_X, REL_Y, RawEvdevEvent, SYN_REPORT, SharedCursorPosition,
    classify_evdev_capabilities, is_self_virtual_device, probe_evdev_input_capture_with_system,
};
use pico_agent::protocol_session::{TransportInboundEvent, attach_tcp_stream, generate_prc1_token};
use pico_ipc::control::{
    ConnectionStateView, ControlCommand, DesktopPortalCapabilities, HostCapabilities,
    VideoCodecCapability, VideoEncoderBackendKind,
};
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch0::{
    SWITCH_NAME_PICO_CONNECT, build_allocate_switch_channel_request,
    build_connect_peer_service_request,
};
use pico_protocol::ch1::{
    AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::frame::{encode_mux_frame_bytes, try_decode_mux_frame};
use pico_protocol::input::evdev::{
    BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, KEY_A, KEY_ENTER, KEY_K, KEY_LEFTALT, KEY_LEFTCTRL,
    KEY_LEFTMETA, KEY_Q, KEY_RIGHTALT, KEY_RIGHTCTRL, KEY_SPACE,
};
use pico_protocol::messages::{
    ApplyConnectPermissionRequest, ConnectPeerServiceRequest, ConnectToExternalDeviceRequest,
    ConnectionType, DeviceInfo, DisplayResolution, DisplayStreamingParam, DynamicCommandEvent,
    InputDeviceEvent, InputDeviceType, MOTION_ACTION_HOVER_ENTER, MOTION_ACTION_HOVER_EXIT,
    MOTION_ACTION_HOVER_MOVE, MOTION_ACTION_MOVE, MOTION_ACTION_SCROLL, MOUSE_MOVE_KEYCODE,
    MOUSE_WHEEL_KEYCODE, MotionEvent, PchActiveEvent, PchRequestEvent, ServiceInfo, ServiceType,
    StartDisplayStreamingRequest, StartSteamVrStreamingRequest, StopDisplayStreamingRequest,
    XrShellInputButtonEvent,
};
use prost::Message as _;
use tokio::io::AsyncReadExt as _;

// =============================================================================
// Shared Injectable In-Memory Evdev Fakes (Zero Real /dev/input Access!)
// =============================================================================

#[derive(Default)]
struct FakeDeviceState {
    pending_events: VecDeque<RawEvdevEvent>,
    pressed_keys: Vec<u16>,
    grabbed: bool,
    grab_calls: Vec<bool>,
    busy_on_grab: bool,
    disconnect_on_read: bool,
}

struct FakeEvdevHandle {
    info: EvdevDeviceInfo,
    state: Arc<Mutex<FakeDeviceState>>,
}

impl EvdevDeviceHandle for FakeEvdevHandle {
    fn info(&self) -> &EvdevDeviceInfo {
        &self.info
    }

    fn raw_fd(&self) -> Option<RawFd> {
        None
    }

    fn read_events(&mut self, out: &mut Vec<RawEvdevEvent>) -> Result<(), i32> {
        let mut g = self.state.lock().unwrap();
        if g.disconnect_on_read {
            return Err(libc::ENODEV);
        }
        while let Some(ev) = g.pending_events.pop_front() {
            out.push(ev);
        }
        Ok(())
    }

    fn set_grab(&mut self, grab: bool) -> EvdevGrabResult {
        let mut g = self.state.lock().unwrap();
        g.grab_calls.push(grab);
        if grab && g.busy_on_grab {
            return EvdevGrabResult::Busy;
        }
        g.grabbed = grab;
        EvdevGrabResult::Acquired
    }

    fn query_pressed_keys(&self) -> Result<Vec<u16>, i32> {
        let g = self.state.lock().unwrap();
        if g.disconnect_on_read {
            return Err(libc::ENODEV);
        }
        Ok(g.pressed_keys.clone())
    }
}

#[derive(Clone, Default)]
struct FakeEvdevRegistry {
    inner: Arc<Mutex<FakeEvdevRegistryInner>>,
}

type FakeDeviceEntry = Result<(EvdevDeviceInfo, Arc<Mutex<FakeDeviceState>>), i32>;

#[derive(Default)]
struct FakeEvdevRegistryInner {
    devices: BTreeMap<String, FakeDeviceEntry>,
    extra_excluded_inodes: Vec<(u64, u64)>,
}

impl FakeEvdevRegistry {
    fn add_device(&self, info: EvdevDeviceInfo) -> Arc<Mutex<FakeDeviceState>> {
        let state = Arc::new(Mutex::new(FakeDeviceState::default()));
        self.inner
            .lock()
            .unwrap()
            .devices
            .insert(info.path.clone(), Ok((info, Arc::clone(&state))));
        state
    }

    fn add_error_device(&self, path: &str, errno: i32) {
        self.inner
            .lock()
            .unwrap()
            .devices
            .insert(path.to_owned(), Err(errno));
    }

    fn exclude_inode(&self, st_dev: u64, st_ino: u64) {
        self.inner
            .lock()
            .unwrap()
            .extra_excluded_inodes
            .push((st_dev, st_ino));
    }

    fn remove_device(&self, path: &str) {
        self.inner.lock().unwrap().devices.remove(path);
    }
}

struct FakeEvdevSystem {
    registry: FakeEvdevRegistry,
}

impl EvdevSystem for FakeEvdevSystem {
    fn scan_device_paths(&mut self) -> Vec<String> {
        self.registry
            .inner
            .lock()
            .unwrap()
            .devices
            .keys()
            .cloned()
            .collect()
    }

    fn open_device(&mut self, path: &str) -> Result<Box<dyn EvdevDeviceHandle>, i32> {
        let guard = self.registry.inner.lock().unwrap();
        match guard.devices.get(path) {
            Some(Ok((info, state))) => Ok(Box::new(FakeEvdevHandle {
                info: info.clone(),
                state: Arc::clone(state),
            })),
            Some(Err(errno)) => Err(*errno),
            None => Err(libc::ENOENT),
        }
    }

    fn extra_excluded_inodes(&self) -> BTreeSet<(u64, u64)> {
        self.registry
            .inner
            .lock()
            .unwrap()
            .extra_excluded_inodes
            .iter()
            .copied()
            .collect()
    }
}

#[derive(Clone, Default)]
struct VecEventSink {
    events: Arc<Mutex<Vec<HostInputCaptureEvent>>>,
}

impl VecEventSink {
    fn drain(&self) -> Vec<HostInputCaptureEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
}

impl HostInputEventSink for VecEventSink {
    fn emit(&self, event: HostInputCaptureEvent) {
        self.events.lock().unwrap().push(event);
    }
}

fn make_mouse_info(
    path: &str,
    name: &str,
    bustype: u16,
    vendor: u16,
    product: u16,
    st_ino: u64,
    hi_res: bool,
) -> EvdevDeviceInfo {
    EvdevDeviceInfo {
        path: path.to_owned(),
        name: name.to_owned(),
        id: EvdevInputId {
            bustype,
            vendor,
            product,
            version: 1,
        },
        st_dev: 7,
        st_ino,
        is_mouse: true,
        is_keyboard: false,
        has_rel_wheel_hi_res: hi_res,
        has_rel_hwheel_hi_res: hi_res,
    }
}

fn make_kbd_info(
    path: &str,
    name: &str,
    bustype: u16,
    vendor: u16,
    product: u16,
    st_ino: u64,
) -> EvdevDeviceInfo {
    EvdevDeviceInfo {
        path: path.to_owned(),
        name: name.to_owned(),
        id: EvdevInputId {
            bustype,
            vendor,
            product,
            version: 1,
        },
        st_dev: 7,
        st_ino,
        is_mouse: false,
        is_keyboard: true,
        has_rel_wheel_hi_res: false,
        has_rel_hwheel_hi_res: false,
    }
}

fn push_rel_syn(dev: &Arc<Mutex<FakeDeviceState>>, dx: i32, dy: i32) {
    let mut g = dev.lock().unwrap();
    if dx != 0 {
        g.pending_events.push_back(RawEvdevEvent {
            type_: EV_REL,
            code: REL_X,
            value: dx,
        });
    }
    if dy != 0 {
        g.pending_events.push_back(RawEvdevEvent {
            type_: EV_REL,
            code: REL_Y,
            value: dy,
        });
    }
    g.pending_events.push_back(RawEvdevEvent {
        type_: EV_SYN,
        code: SYN_REPORT,
        value: 0,
    });
}

fn push_key_syn(dev: &Arc<Mutex<FakeDeviceState>>, code: u16, pressed: bool) {
    let mut g = dev.lock().unwrap();
    if pressed {
        if !g.pressed_keys.contains(&code) {
            g.pressed_keys.push(code);
        }
    } else {
        g.pressed_keys.retain(|k| *k != code);
    }
    g.pending_events.push_back(RawEvdevEvent {
        type_: EV_KEY,
        code,
        value: i32::from(pressed),
    });
    g.pending_events.push_back(RawEvdevEvent {
        type_: EV_SYN,
        code: SYN_REPORT,
        value: 0,
    });
}

fn set_bit(bits: &mut [u8], code: usize) {
    bits[code / 8] |= 1u8 << (code % 8);
}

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
    // in a single SYN_REPORT frame -> MUST coalesce into ONE detent (+100.0, -100.0), NEVER double!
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
                (rel.x + 100.0).abs() < 0.01,
                "expected -100.0, got {}",
                rel.x
            );
            assert!(
                (rel.y - 100.0).abs() < 0.01,
                "expected +100.0, got {}",
                rel.y
            );
        }
        other => panic!("expected coalesced wheel InputDeviceEvent, got {other:?}"),
    }

    // Standard REL_WHEEL-only device (keyd virtual pointer) emits +100.0 for REL_WHEEL = +1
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
    }
    engine.poll_device("/dev/input/event21", now, &sink);
    let std_wheel = sink.drain();
    assert_eq!(std_wheel.len(), 1);
    assert!(matches!(
        &std_wheel[0],
        HostInputCaptureEvent::InputDevice(ev)
            if ev.keycode == MOUSE_WHEEL_KEYCODE
                && ev.relative.is_some_and(|r| (r.y - 100.0).abs() < 0.01)
    ));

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

// =============================================================================
// Shared DaemonCore Harness Helpers for End-to-End S09 Lifecycle Tests
// =============================================================================

#[derive(Clone, Debug, PartialEq)]
enum DesktopOp {
    MotionAbs(String, i32, i32),
    MotionRel(i32, i32),
    Button(u32, bool),
    Scroll(i32, i32),
    Key(u16, bool),
    ReleaseAll,
}

struct RecordingDesktopBackend {
    ops: Arc<Mutex<Vec<DesktopOp>>>,
}

impl DesktopInputBackend for RecordingDesktopBackend {
    fn tier(&self) -> DesktopInputTier {
        DesktopInputTier::Custom
    }
    fn update_displays(&mut self, _displays: &[DisplayTargetGeometry]) {}
    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        self.ops.lock().unwrap().push(DesktopOp::MotionAbs(
            display_id.to_owned(),
            (norm_x * 1000.0).round() as i32,
            (norm_y * 1000.0).round() as i32,
        ));
        Ok(())
    }
    fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(DesktopOp::MotionRel(dx.round() as i32, dy.round() as i32));
        Ok(())
    }
    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(DesktopOp::Button(evdev_button, pressed));
        Ok(())
    }
    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        self.ops.lock().unwrap().push(DesktopOp::Scroll(
            (dx * 100.0).round() as i32,
            (dy * 100.0).round() as i32,
        ));
        Ok(())
    }
    fn key(&mut self, evdev_key: u16, pressed: bool) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(DesktopOp::Key(evdev_key, pressed));
        Ok(())
    }
    fn release_all(&mut self) -> Result<(), String> {
        self.ops.lock().unwrap().push(DesktopOp::ReleaseAll);
        Ok(())
    }
}

#[derive(Default)]
struct MockCaptureState {
    edge_push_enabled: bool,
    pch_active: bool,
    kbd_forward: bool,
    exit_calls: usize,
    held_keys: Vec<u16>,
    sink: Option<Arc<dyn HostInputEventSink>>,
}

struct MockEvdevCaptureBackend {
    state: Arc<Mutex<MockCaptureState>>,
}

impl CustomHostCaptureBackend for MockEvdevCaptureBackend {
    fn backend_name(&self) -> String {
        "Linux evdev (/dev/input)".to_owned()
    }

    fn on_attach_sink(&mut self, sink: Arc<dyn HostInputEventSink>) {
        self.state.lock().unwrap().sink = Some(sink);
    }

    fn on_configure_edge_push(&mut self, enabled: bool) {
        self.state.lock().unwrap().edge_push_enabled = enabled;
    }

    fn on_enter_pch(&mut self, keyboard_forward: bool, _sink: &dyn HostInputEventSink) {
        let mut g = self.state.lock().unwrap();
        g.pch_active = true;
        g.kbd_forward = keyboard_forward;
    }

    fn on_set_keyboard_forward(&mut self, forward: bool, sink: &dyn HostInputEventSink) {
        let mut g = self.state.lock().unwrap();
        let was_on = g.kbd_forward;
        g.kbd_forward = forward;
        let released_keys: Vec<InputDeviceEvent> = if was_on && !forward {
            std::mem::take(&mut g.held_keys)
                .into_iter()
                .map(|k| InputDeviceEvent::keyboard_uinput(k, false))
                .collect()
        } else {
            Vec::new()
        };
        drop(g);
        if was_on && !forward {
            sink.emit(HostInputCaptureEvent::KeyboardForwardStopped { released_keys });
        }
    }

    fn on_exit_pch(
        &mut self,
        remote_initiated: bool,
        reason: HostCaptureDeactivateReason,
        sink: &dyn HostInputEventSink,
    ) {
        let mut g = self.state.lock().unwrap();
        let was_active = g.pch_active;
        g.pch_active = false;
        g.kbd_forward = false;
        g.exit_calls += 1;
        let released_keys: Vec<InputDeviceEvent> = std::mem::take(&mut g.held_keys)
            .into_iter()
            .map(|k| InputDeviceEvent::keyboard_uinput(k, false))
            .collect();
        drop(g);
        if was_active {
            sink.emit(HostInputCaptureEvent::Deactivated {
                reason,
                released_buttons: Vec::new(),
                released_keys,
                emit_keyboard_reset: true,
                emit_pch_inactive: !remote_initiated,
            });
        }
    }
}

struct LoopbackPeer {
    conn_id: ConnId,
    stream: tokio::net::TcpStream,
    buf: BytesMut,
}

impl LoopbackPeer {
    fn send_ch0(&self, core: &mut DaemonCore, pkt: &pico_protocol::ch0::Ch0Packet) {
        let payload = pkt.encode().unwrap();
        let raw = encode_mux_frame_bytes(0, payload.as_ref()).unwrap();
        let mut buf = BytesMut::from(raw.as_ref());
        let frame = try_decode_mux_frame(&mut buf).unwrap().unwrap();
        core.handle_transport_event(TransportInboundEvent::Frame {
            conn_id: self.conn_id,
            frame,
        });
    }

    fn send_auth(&self, core: &mut DaemonCore, ev: AuthCh1Event) {
        let raw = encode_ch1_mux_frame(1, &Ch1EventEnvelope::Auth(ev)).unwrap();
        let mut buf = BytesMut::from(raw.as_ref());
        let frame = try_decode_mux_frame(&mut buf).unwrap().unwrap();
        core.handle_transport_event(TransportInboundEvent::Frame {
            conn_id: self.conn_id,
            frame,
        });
    }

    fn send_pre_auth(&self, core: &mut DaemonCore, ev: PreAuthCh1Event) {
        let raw = encode_ch1_mux_frame(1, &Ch1EventEnvelope::PreAuth(ev)).unwrap();
        let mut buf = BytesMut::from(raw.as_ref());
        let frame = try_decode_mux_frame(&mut buf).unwrap().unwrap();
        core.handle_transport_event(TransportInboundEvent::Frame {
            conn_id: self.conn_id,
            frame,
        });
    }

    async fn drain_ch1(&mut self, wait: Duration) -> Vec<Ch1EventEnvelope> {
        let deadline = Instant::now() + wait;
        let mut out = Vec::new();
        loop {
            while let Ok(Some(frame)) = try_decode_mux_frame(&mut self.buf) {
                if frame.channel == 1
                    && let Ok(env) = decode_ch1_event(&frame.payload)
                {
                    out.push(env);
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let mut tmp = [0u8; 4096];
            match tokio::time::timeout(
                remaining.min(Duration::from_millis(20)),
                self.stream.read(&mut tmp),
            )
            .await
            {
                Ok(Ok(n)) if n > 0 => {
                    self.buf.extend_from_slice(&tmp[..n]);
                }
                _ => {
                    if !out.is_empty() {
                        break;
                    }
                }
            }
        }
        out
    }
}

async fn pump_cap_rx(
    core: &mut DaemonCore,
    rx: &mpsc::Receiver<HostInputCaptureEvent>,
    wait: Duration,
) {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        let mut any = false;
        while let Ok(ev) = rx.try_recv() {
            core.handle_host_input_capture_event(ev);
            any = true;
        }
        if any {
            tokio::time::sleep(Duration::from_millis(15)).await;
            while let Ok(ev) = rx.try_recv() {
                core.handle_host_input_capture_event(ev);
            }
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn make_authorized_core(
    tag: &str,
    auto_km: bool,
    km_only: bool,
) -> (
    DaemonCore,
    LoopbackPeer,
    Arc<Mutex<MockCaptureState>>,
    mpsc::Receiver<HostInputCaptureEvent>,
    Arc<Mutex<Vec<DesktopOp>>>,
) {
    let shm = Arc::new(
        TrackingShmWriter::create(&format!("pico-stageb-{tag}-{}", std::process::id())).unwrap(),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm));
    core.set_host_capabilities(HostCapabilities {
        video_and_memory: pico_ipc::control::VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            ..Default::default()
        },
        desktop_portal: DesktopPortalCapabilities {
            wayland_image_copy_capture: true,
            wayland_virtual_pointer: true,
            wayland_virtual_keyboard: true,
            evdev_input_capture: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let mut phys = PhysicalDisplayInfo::headless_fallback();
    phys.display_id = "123456789".to_owned();
    phys.connector_name = "DP-1".to_owned();
    phys.native_width = 1920;
    phys.native_height = 1080;
    phys.stream_width = 1920;
    phys.stream_height = 1080;
    phys.refresh_hz = 60;
    phys.origin_x = 0;
    phys.origin_y = 0;
    core.set_physical_displays_override(Some(vec![phys]));

    let desktop_ops = Arc::new(Mutex::new(Vec::new()));
    core.set_desktop_input_injector(DesktopInputInjector::with_backend(Box::new(
        RecordingDesktopBackend {
            ops: Arc::clone(&desktop_ops),
        },
    )));

    let cap_state = Arc::new(Mutex::new(MockCaptureState::default()));
    let (cap_tx, cap_rx) = mpsc::channel();
    let capture = HostInputCapture::spawn_custom(
        Box::new(MockEvdevCaptureBackend {
            state: Arc::clone(&cap_state),
        }),
        Arc::new(cap_tx),
    )
    .unwrap();
    core.set_host_input_capture(Some(capture));

    core.execute_control_command(
        None,
        ControlCommand::UpdateConnectPolicy {
            confirm_wireless_connect: false,
            auto_connect: false,
            auto_km_reverse_control: auto_km,
        },
    )
    .unwrap();

    let ready_ev = cap_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("custom mock capture backend must emit BackendReady");
    core.handle_host_input_capture_event(ready_ev);
    while let Ok(ev) = cap_rx.try_recv() {
        core.handle_host_input_capture_event(ev);
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (peer_stream, (agent_stream, peer_addr)) =
        tokio::try_join!(tokio::net::TcpStream::connect(addr), listener.accept()).unwrap();
    let (inbound_tx, _inbound_rx) = tokio::sync::mpsc::channel(64);
    let conn_id = core.allocate_conn_id();
    core.attach_new_transport(attach_tcp_stream(
        conn_id,
        agent_stream,
        peer_addr,
        generate_prc1_token(),
        false,
        Duration::from_secs(60),
        inbound_tx,
    ));
    core.channel_table.register_switch_control(1, &[2]).unwrap();

    let peer = LoopbackPeer {
        conn_id,
        stream: peer_stream,
        buf: BytesMut::new(),
    };
    peer.send_ch0(
        &mut core,
        &build_connect_peer_service_request(
            1,
            &ConnectPeerServiceRequest {
                device_info: Some(DeviceInfo {
                    device_id: "hmd-test-1".to_owned(),
                    device_name: "PICO 4 Ultra".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "6.3.1".to_owned(),
                }),
                service_info: Some(ServiceInfo {
                    service_id: "hmd-svc-1".to_owned(),
                    service_name: "PICO".to_owned(),
                    service_version: "2.5.6.7".to_owned(),
                    service_type: ServiceType::StreamingServiceMrExternal.as_i32(),
                }),
                connection_id: "conn_stageb".to_owned(),
                session_token: String::new(),
            },
        ),
    );
    peer.send_ch0(
        &mut core,
        &build_allocate_switch_channel_request(2, SWITCH_NAME_PICO_CONNECT, 1),
    );
    peer.send_pre_auth(
        &mut core,
        PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd-test-1".to_owned(),
                device_name: "PICO 4 Ultra".to_owned(),
                device_os_type: "android".to_owned(),
                device_version: "5.12.0".to_owned(),
            }),
            connection_type: ConnectionType::Tcp.as_i32(),
            token: String::new(),
        }),
    );
    peer.send_pre_auth(
        &mut core,
        PreAuthCh1Event::ConnectRequest(Box::new(ConnectToExternalDeviceRequest {
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            local_address: "127.0.0.1".to_owned(),
            peer_address: "127.0.0.1".to_owned(),
            is_only_km_reverse_control: km_only,
            hmd_device_info: Some(DeviceInfo {
                device_id: "hmd-test-1".to_owned(),
                device_name: "PICO 4 Ultra".to_owned(),
                device_os_type: "android".to_owned(),
                device_version: "5.12.0".to_owned(),
            }),
            app_info: None,
        })),
    );
    assert!(
        matches!(
            core.build_current_state_view().connection_state,
            ConnectionStateView::Authorized(_)
        ),
        "make_authorized_core must reach Authorized state, got {:?}",
        core.build_current_state_view().connection_state
    );

    (core, peer, cap_state, cap_rx, desktop_ops)
}

// =============================================================================
// 6. Handover RTT Bounded FIFO Queue (0 Dropped Frames) & Timeout / Reject Rollback
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_core_handover_rtt_fifo_queue_zero_frame_loss_and_timeout_rollback() {
    let (mut core, mut peer, cap_state, cap_rx, _desktop_ops) =
        make_authorized_core("fifo-rtt", false, false).await;
    // Start desktop streaming so passive outer-edge push is armed in State A.
    peer.send_auth(
        &mut core,
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "fifo_start_desk".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "123456789".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 15_000,
                reason: None,
                capture_resolution: None,
            }],
        }),
    );
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;

    // 1) EdgePushTriggered -> PCHRequestEvent::enter; events during RTT queue in exact FIFO order!
    cap_state.lock().unwrap().pch_active = true;
    core.handle_host_input_capture_event(HostInputCaptureEvent::EdgePushTriggered(EdgeEntryInfo {
        display_id: "123456789".to_owned(),
        edge: OuterScreenEdge::Right,
        norm_x: 1.0,
        norm_y: 0.4,
    }));

    let req_frames = peer.drain_ch1(Duration::from_millis(200)).await;
    assert!(req_frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
            active: true,
            cursor_screen_object_id: 123456789,
            mouse_position_x,
            mouse_position_y,
        })) if (*mouse_position_x - 1.0).abs() < 0.01 && (*mouse_position_y - 0.4).abs() < 0.01
    )));

    // Feed motion + click + wheel while awaiting headset PCHActiveEvent(true)
    let ev_move = InputDeviceEvent::mouse_move_relative(15.0, -5.0);
    let ev_down = InputDeviceEvent::mouse_button_evdev(BTN_LEFT, true).unwrap();
    let ev_up = InputDeviceEvent::mouse_button_evdev(BTN_LEFT, false).unwrap();
    let ev_wheel = InputDeviceEvent::mouse_scroll(0.0, 100.0);
    for ev in [&ev_move, &ev_down, &ev_up, &ev_wheel] {
        core.handle_host_input_capture_event(HostInputCaptureEvent::InputDevice(ev.clone()));
    }
    assert!(
        peer.drain_ch1(Duration::from_millis(50)).await.is_empty(),
        "events during handshake RTT must wait in FIFO queue until PCHActiveEvent(true)"
    );

    // Headset confirms PCHActiveEvent(true) -> PC echoes PCHActiveEvent(true) + flushes ALL 4 queued events in order!
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    let mut flushed = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(1);
    while flushed.len() < 5 && Instant::now() < deadline {
        flushed.extend(peer.drain_ch1(Duration::from_millis(50)).await);
    }
    assert!(matches!(
        flushed.first(),
        Some(Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
            PchActiveEvent { active: true, .. }
        )))
    ));
    let flushed_inputs: Vec<InputDeviceEvent> = flushed[1..]
        .iter()
        .filter_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)) => Some(ev.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        flushed_inputs,
        vec![
            ev_move.clone(),
            ev_down.clone(),
            ev_up.clone(),
            ev_wheel.clone()
        ],
        "FIFO queue must flush all buffered deltas, clicks, and wheel events with 0 dropped frames"
    );

    // Exit cleanly via headset PCHActiveEvent(false) (asymmetric: NEVER echo PCHActive/PCHRequest!)
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: false,
            show_cursor: false,
        }),
    );
    pump_cap_rx(&mut core, &cap_rx, Duration::from_millis(150)).await;
    let exit_frames = peer.drain_ch1(Duration::from_millis(80)).await;
    assert!(
        !exit_frames.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(_))
                | Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(_))
        )),
        "headset PCHActiveEvent(false) must NEVER be echoed; got {exit_frames:?}"
    );
    assert!(!cap_state.lock().unwrap().pch_active);

    // 2) Handover timeout rollback clears queued events and releases grab!
    core.set_pch_handover_timeout(Duration::from_millis(30));
    tokio::time::sleep(Duration::from_millis(450)).await;
    cap_state.lock().unwrap().pch_active = true;
    core.handle_host_input_capture_event(HostInputCaptureEvent::EdgePushTriggered(EdgeEntryInfo {
        display_id: "123456789".to_owned(),
        edge: OuterScreenEdge::Right,
        norm_x: 1.0,
        norm_y: 0.5,
    }));
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;
    core.handle_host_input_capture_event(HostInputCaptureEvent::InputDevice(ev_move.clone()));
    assert!(core.next_pch_handover_deadline().is_some());

    tokio::time::sleep(Duration::from_millis(45)).await;
    assert!(core.check_pch_handover_timeout());
    pump_cap_rx(&mut core, &cap_rx, Duration::from_millis(150)).await;
    let rolled_back = peer.drain_ch1(Duration::from_millis(150)).await;
    assert!(rolled_back.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
            active: false,
            ..
        }))
    )));
    assert!(!cap_state.lock().unwrap().pch_active);

    // Subsequent fresh PCHActiveEvent(true) must NOT flush stale events from timed-out handover!
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    let fresh = peer.drain_ch1(Duration::from_millis(100)).await;
    assert_eq!(
        fresh.len(),
        1,
        "stale queued events must have been cleared on timeout"
    );
    assert!(matches!(
        &fresh[0],
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent { active: true, .. }))
    ));
}

// =============================================================================
// 7. Three Native Entries, Live `paint_cursors` Toggle & Unified 3D Reflection
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_core_three_native_entries_live_paint_cursors_and_unified_3d_reflection() {
    // Entry 2a: auto_km_reverse_control = true MUST follow official S01_r02 / S09 / S10 wire order:
    // deliver `"autoKmReverseControl":true` in ConnectToExternalDeviceResponse WITHOUT unilaterally
    // grabbing the host physical mouse or sending an unrequested PCHActiveEvent(true) while the
    // headset may still be on a VR launcher / guardian / dialog screen; enter State B & echo
    // PCHActiveEvent(true) immediately once the headset sends PCHActiveEvent(true) (S01_r02 f#100->101).
    let (mut core_auto, mut peer_auto, cap_auto, _rx_auto, _) =
        make_authorized_core("auto-km", true, false).await;
    assert!(
        !core_auto.is_pch_control_engaged(),
        "PC must not unilaterally grab host mouse before headset sends PCHActiveEvent(true)"
    );
    assert!(core_auto.effective_desktop_paint_cursors());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!cap_auto.lock().unwrap().pch_active);
    let auto_init_frames = peer_auto.drain_ch1(Duration::from_millis(80)).await;
    assert!(
        !auto_init_frames.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent { active: true, .. }))
        )),
        "PC must never emit unrequested PCHActiveEvent(true) on connect"
    );
    assert!(
        auto_init_frames.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(resp))
                if resp.config_json_str.contains("\"autoKmReverseControl\":true")
        )),
        "ConnectToExternalDeviceResponse must carry autoKmReverseControl:true"
    );
    // Headset becomes ready and sends PCHActiveEvent(true) -> PC enters State B & echoes immediately!
    peer_auto.send_auth(
        &mut core_auto,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    assert!(core_auto.is_pch_control_engaged());
    assert!(!core_auto.effective_desktop_paint_cursors());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(cap_auto.lock().unwrap().pch_active);
    assert!(!cap_auto.lock().unwrap().kbd_forward);
    let auto_echo_frames = peer_auto.drain_ch1(Duration::from_millis(80)).await;
    assert!(auto_echo_frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent { active: true, .. }))
    )));

    // Entry 2b: pure KM-only session (is_only_km_reverse_control = true) initiates standard 3-step
    // handshake (`PCHRequestEvent::enter` + 2s timeout rollback guard, ZERO premature mouse grab
    // before confirmation) and enters State B upon receiving headset `PCHActiveEvent(true)`!
    let (mut core_km_only, mut peer_km, cap_km, _rx_km, _) =
        make_authorized_core("km-only", false, true).await;
    assert!(core_km_only.is_pch_control_engaged());
    assert!(
        core_km_only.next_pch_handover_deadline().is_some(),
        "PC-initiated KM-only handover must arm the 2s timeout rollback deadline"
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !cap_km.lock().unwrap().pch_active,
        "physical mouse must NOT be grabbed before headset confirms PCHActiveEvent(true)"
    );
    let km_req_frames = peer_km.drain_ch1(Duration::from_millis(80)).await;
    assert!(km_req_frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
            active: true,
            ..
        }))
    )));
    peer_km.send_auth(
        &mut core_km_only,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(cap_km.lock().unwrap().pch_active);
    let km_echo_frames = peer_km.drain_ch1(Duration::from_millis(80)).await;
    assert!(km_echo_frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent { active: true, .. }))
    )));

    // Entry 2c: Toggling `UpdateConnectPolicy(auto_km = true)` from GUI while idle (no active
    // desktop stream) sends `ChangeConfigEvent` ONLY and never grabs the mouse; toggling during
    // an active desktop stream sends `ChangeConfigEvent` FIRST, then `PCHRequestEvent::enter`
    // with 2s timeout auto-rollback if the headset does not answer!
    let (mut core_toggle, mut peer_toggle, cap_toggle, _rx_toggle, _) =
        make_authorized_core("toggle-auto-km", false, false).await;
    let _ = peer_toggle.drain_ch1(Duration::from_millis(80)).await;
    core_toggle
        .execute_control_command(
            None,
            ControlCommand::UpdateConnectPolicy {
                confirm_wireless_connect: false,
                auto_connect: false,
                auto_km_reverse_control: true,
            },
        )
        .unwrap();
    assert!(!core_toggle.is_pch_control_engaged());
    assert!(!cap_toggle.lock().unwrap().pch_active);
    let idle_toggle_frames = peer_toggle.drain_ch1(Duration::from_millis(80)).await;
    assert!(idle_toggle_frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(cfg))
            if cfg.config_json_string.contains("\"autoKmReverseControl\":true")
    )));
    assert!(!idle_toggle_frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(_))
            | Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(_))
    )));
    // Reset to false, start desktop stream, then toggle auto_km = true -> ChangeConfig BEFORE PchRequest(enter) + timeout rollback!
    core_toggle
        .execute_control_command(
            None,
            ControlCommand::UpdateConnectPolicy {
                confirm_wireless_connect: false,
                auto_connect: false,
                auto_km_reverse_control: false,
            },
        )
        .unwrap();
    peer_toggle.send_auth(
        &mut core_toggle,
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "start_toggle_desk".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "123456789".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 15_000,
                reason: None,
                capture_resolution: None,
            }],
        }),
    );
    let _ = peer_toggle.drain_ch1(Duration::from_millis(80)).await;
    core_toggle.set_pch_handover_timeout(Duration::from_millis(40));
    core_toggle
        .execute_control_command(
            None,
            ControlCommand::UpdateConnectPolicy {
                confirm_wireless_connect: false,
                auto_connect: false,
                auto_km_reverse_control: true,
            },
        )
        .unwrap();
    assert!(core_toggle.next_pch_handover_deadline().is_some());
    assert!(
        !cap_toggle.lock().unwrap().pch_active,
        "GUI mouse click must never be pre-grabbed before headset PCHActiveEvent(true)"
    );
    let active_toggle_frames = peer_toggle.drain_ch1(Duration::from_millis(80)).await;
    let change_cfg_pos = active_toggle_frames
        .iter()
        .position(|e| matches!(e, Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(_))))
        .expect("must emit ChangeConfigEvent");
    let pch_req_pos = active_toggle_frames
        .iter()
        .position(|e| {
            matches!(
                e,
                Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
                    active: true,
                    ..
                }))
            )
        })
        .expect("must emit PCHRequestEvent(enter) during active desktop stream");
    assert!(
        change_cfg_pos < pch_req_pos,
        "ChangeConfigEvent must be sent BEFORE PCHRequestEvent(enter)"
    );
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(core_toggle.check_pch_handover_timeout());
    assert!(!core_toggle.is_pch_control_engaged());
    core_toggle.stop_all_wireless_streaming();

    // Entry 1 + live desktop video `paint_cursors` toggle + multi-display 90Hz reflection
    let (mut core, mut peer, cap_state, cap_rx, desktop_ops) =
        make_authorized_core("paint-cursors-s09", false, false).await;
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;

    // Start desktop stream (State A -> paint_cursors starts TRUE in capture config)
    peer.send_auth(
        &mut core,
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "start_desk_1".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "123456789".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 15_000,
                reason: None,
                capture_resolution: None,
            }],
        }),
    );
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;
    assert!(core.effective_desktop_paint_cursors());
    let (cfg_a, _, _) = core
        .prepare_desktop_stream_capture_source(1, "123456789", false)
        .unwrap();
    assert!(cfg_a.paint_cursors);

    // Enter State B via headset PCHActiveEvent(true) -> paint_cursors flips FALSE
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    assert!(core.is_pch_control_engaged());
    assert!(!core.effective_desktop_paint_cursors());
    let (cfg_b, _, _) = core
        .prepare_desktop_stream_capture_source(1, "123456789", false)
        .unwrap();
    assert!(!cfg_b.paint_cursors);
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;
    desktop_ops.lock().unwrap().clear();

    // Traverse physical display ("123456789") AND virtual extended display ("987654321") at 90Hz:
    // ZERO PCH exits, exact [0.0, 1.0] coordinates & reflected clicks delivered to DesktopInputInjector!
    for (disp, nx, ny) in [("123456789", 0.0, 0.0), ("987654321", 1.0, 1.0)] {
        peer.send_auth(
            &mut core,
            AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
                sample_time_ms: 1000,
                source_type: 99,
                button_id: 0,
                active: true,
            }),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::Motion(MotionEvent {
                hmd_timestamp_ms: 1005,
                display_id: disp.to_owned(),
                source_or_tool_type: 7,
                action: MOTION_ACTION_HOVER_ENTER,
                norm_x: nx,
                norm_y: ny,
                axis_type: 0,
                axis_value: 0,
            }),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::Motion(MotionEvent {
                hmd_timestamp_ms: 1016,
                display_id: disp.to_owned(),
                source_or_tool_type: 7,
                action: MOTION_ACTION_HOVER_MOVE,
                norm_x: nx,
                norm_y: ny,
                axis_type: 0,
                axis_value: 0,
            }),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::InputDevice(InputDeviceEvent::mouse_button(
                pico_protocol::input::MOUSE_BTN_LEFT,
                true,
            )),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::Motion(MotionEvent {
                hmd_timestamp_ms: 1027,
                display_id: disp.to_owned(),
                source_or_tool_type: 7,
                action: MOTION_ACTION_MOVE,
                norm_x: 0.5,
                norm_y: 0.5,
                axis_type: 0,
                axis_value: 0,
            }),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::InputDevice(InputDeviceEvent::mouse_button(
                pico_protocol::input::MOUSE_BTN_LEFT,
                false,
            )),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::Motion(MotionEvent {
                hmd_timestamp_ms: 1038,
                display_id: disp.to_owned(),
                source_or_tool_type: 7,
                action: MOTION_ACTION_HOVER_EXIT,
                norm_x: 0.5,
                norm_y: 0.5,
                axis_type: 0,
                axis_value: 0,
            }),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
                sample_time_ms: 1039,
                source_type: 99,
                button_id: 0,
                active: false,
            }),
        );
    }

    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(core.is_pch_control_engaged());
    assert!(cap_state.lock().unwrap().pch_active);
    assert!(
        peer.drain_ch1(Duration::from_millis(50)).await.is_empty(),
        "0 PCH mode transitions permitted across arbitrary physical/virtual 3D desktop windows"
    );
    {
        let ops = desktop_ops.lock().unwrap();
        assert!(ops.contains(&DesktopOp::MotionAbs("123456789".to_owned(), 0, 0)));
        assert!(ops.contains(&DesktopOp::MotionAbs("987654321".to_owned(), 1000, 1000)));
        assert!(ops.contains(&DesktopOp::Button(BTN_LEFT, true)));
        assert!(ops.contains(&DesktopOp::Button(BTN_LEFT, false)));
    }

    // Exit paths restore embedded video cursor (`paint_cursors == true`) and release capture:
    // Exit via StopDisplayStreamingRequest
    peer.send_auth(
        &mut core,
        AuthCh1Event::StopDisplayStreamingRequest(StopDisplayStreamingRequest {
            request_id: "stop_desk_1".to_owned(),
            reason_or_flag: 0,
            display_id: "123456789".to_owned(),
        }),
    );
    pump_cap_rx(&mut core, &cap_rx, Duration::from_millis(150)).await;
    assert!(!core.is_pch_control_engaged());
    assert!(core.effective_desktop_paint_cursors());

    // Re-enter State B, then enter VR 6DoF game mode -> exits PCH & restores paint_cursors
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    assert!(core.is_pch_control_engaged());
    assert!(!core.effective_desktop_paint_cursors());
    peer.send_auth(
        &mut core,
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "vr_start".to_owned(),
        }),
    );
    pump_cap_rx(&mut core, &cap_rx, Duration::from_millis(150)).await;
    assert!(!core.is_pch_control_engaged());
    assert!(core.effective_desktop_paint_cursors());
    assert!(!cap_state.lock().unwrap().pch_active);
}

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
        InputDeviceEvent::mouse_scroll(0.0, 100.0),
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
        InputDeviceEvent::mouse_scroll(0.0, 100.0),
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
        InputDeviceEvent::mouse_scroll(0.0, -100.0),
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
        InputDeviceEvent::mouse_scroll(0.0, -100.0),
    ));
    peer2.send_auth(
        &mut core2,
        AuthCh1Event::InputDevice(InputDeviceEvent::mouse_scroll(0.0, -100.0)),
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
