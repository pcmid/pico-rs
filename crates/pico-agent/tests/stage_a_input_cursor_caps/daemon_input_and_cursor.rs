use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pico_agent::capabilities::PhysicalDisplayInfo;
use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
use pico_agent::cursor_style::{
    CursorBitmapSample, CursorObservation, CursorPixelFormat, CursorStyleClassifier,
    CursorStyleDeduplicator, XCursorImage, classify_cursor_geometry,
    normalize_cursor_to_premul_rgba, parse_xcursor_bytes,
};
use pico_agent::daemon_core::{DaemonCore, DesktopCursorStyleUpdate};
use pico_agent::desktop_capture::{
    build_pipewire_meta_cursor_param_pod, select_portal_cursor_mode,
};
use pico_agent::desktop_input::DesktopInputInjector;
use pico_agent::protocol_session::{TransportInboundEvent, attach_tcp_stream, generate_prc1_token};
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event, encode_ch1_mux_frame};
use pico_protocol::frame::try_decode_mux_frame;
use pico_protocol::input::evdev::{BTN_LEFT, BTN_RIGHT, KEY_A, KEY_ENTER};
use pico_protocol::input::{MOTION_AXIS_HSCROLL, MOTION_AXIS_VSCROLL, MouseCursorStyle};
use pico_protocol::messages::{
    InputDeviceEvent, InputDeviceType, MOTION_ACTION_DOWN, MOTION_ACTION_HOVER_MOVE,
    MOTION_ACTION_SCROLL, MOTION_ACTION_UP, MotionEvent, XR_SHELL_SOURCE_DISPLAY_REGION,
    XrShellInputButtonEvent,
};
use tokio::sync::mpsc;

use crate::common_helpers::*;

/// Build a synthetic valid XCursor (`"Xcur"`) binary buffer for isolated unit tests.
fn encode_test_xcursor_bytes(images: &[XCursorImage]) -> Vec<u8> {
    const XCUR_MAGIC: &[u8; 4] = b"Xcur";
    const XCUR_IMAGE_TYPE: u32 = 0xfffd_0002;
    let header_size = 16u32;
    let ntoc = images.len() as u32;
    let toc_size = images.len() * 12;
    let mut pos = (header_size as usize) + toc_size;

    let mut out = Vec::new();
    out.extend_from_slice(XCUR_MAGIC);
    out.extend_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(&0x0001_0000u32.to_le_bytes());
    out.extend_from_slice(&ntoc.to_le_bytes());

    for img in images {
        out.extend_from_slice(&XCUR_IMAGE_TYPE.to_le_bytes());
        out.extend_from_slice(&img.nominal_size.to_le_bytes());
        out.extend_from_slice(&(pos as u32).to_le_bytes());
        pos += 36 + img.bgra_premul.len();
    }

    for img in images {
        out.extend_from_slice(&36u32.to_le_bytes());
        out.extend_from_slice(&XCUR_IMAGE_TYPE.to_le_bytes());
        out.extend_from_slice(&img.nominal_size.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&img.width.to_le_bytes());
        out.extend_from_slice(&img.height.to_le_bytes());
        out.extend_from_slice(&img.xhot.to_le_bytes());
        out.extend_from_slice(&img.yhot.to_le_bytes());
        out.extend_from_slice(&img.delay_ms.to_le_bytes());
        out.extend_from_slice(&img.bgra_premul);
    }

    out
}

#[tokio::test]
async fn daemon_core_routes_desktop_input_gates_switch_releases_stuck_keys_and_dedups_cursor_style()
{
    let shm_writer = Arc::new(TrackingShmWriter::create("stage-a-daemon-core-test").unwrap());
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));

    let log = Arc::new(Mutex::new(Vec::<MockInputEvent>::new()));
    core.set_desktop_input_injector(DesktopInputInjector::with_backend(Box::new(
        RecordingInputBackend {
            log: Arc::clone(&log),
        },
    )));

    // Attach loopback TCP transport so we can inspect real Ch1 MouseCursorStyleEvent wire frames
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (mut peer_tcp, (agent_tcp, peer_addr)) =
        tokio::try_join!(tokio::net::TcpStream::connect(addr), listener.accept(),).unwrap();
    let (inbound_tx, _inbound_rx) = mpsc::channel(64);
    let conn_id = core.allocate_conn_id();
    core.attach_new_transport(attach_tcp_stream(
        conn_id,
        agent_tcp,
        peer_addr,
        generate_prc1_token(),
        false,
        Duration::from_secs(60),
        inbound_tx,
    ));
    core.channel_table.register_switch_control(1, &[2]).unwrap();

    // Enter Authorized session with deterministic numeric physical display
    let grant = core.media_gate.grant();
    let session_gen = grant.generation();
    let phys_display = PhysicalDisplayInfo::headless_fallback();
    let phys_id = phys_display.display_id.clone();
    assert!(
        phys_id.len() <= 9 && phys_id.parse::<u64>().is_ok_and(|id| id > 0),
        "physical display_id must be a non-zero <=9-digit decimal string: {phys_id}"
    );
    let mut session = AuthorizedSession::new(
        "PICO Test HMD".to_owned(),
        "127.0.0.1".to_owned(),
        grant,
        Arc::clone(&shm_writer),
    )
    .with_physical_displays(vec![phys_display]);
    session.video_streaming_active = true;
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    // Helper to inject inbound Ch1 auth frame into DaemonCore
    let send_inbound_ch1 = |core: &mut DaemonCore, ev: AuthCh1Event| {
        let raw = encode_ch1_mux_frame(1, &Ch1EventEnvelope::Auth(ev)).unwrap();
        let mut buf = BytesMut::from(raw.as_ref());
        let frame = try_decode_mux_frame(&mut buf).unwrap().unwrap();
        core.handle_transport_event(TransportInboundEvent::Frame { conn_id, frame });
    };

    // 1) MotionEvent: hover, down, up, vertical & horizontal scroll
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 100,
            display_id: phys_id.clone(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_HOVER_MOVE,
            norm_x: 0.4,
            norm_y: 0.6,
            axis_type: 0,
            axis_value: 0,
        }),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 110,
            display_id: phys_id.clone(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_DOWN,
            norm_x: 0.4,
            norm_y: 0.6,
            axis_type: 0,
            axis_value: 0,
        }),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 120,
            display_id: phys_id.clone(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_UP,
            norm_x: 0.4,
            norm_y: 0.6,
            axis_type: 0,
            axis_value: 0,
        }),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 130,
            display_id: phys_id.clone(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_SCROLL,
            norm_x: 0.4,
            norm_y: 0.6,
            axis_type: MOTION_AXIS_VSCROLL,
            axis_value: 3,
        }),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 135,
            display_id: phys_id.clone(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_SCROLL,
            norm_x: 0.4,
            norm_y: 0.6,
            axis_type: MOTION_AXIS_HSCROLL,
            axis_value: -2,
        }),
    );

    // 2) XRShellInputButtonEvent: display region enter (99, active=true) / leave (99, active=false)
    //    must NOT inject BTN_LEFT, and leaving triggers ReleaseAll.
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 140,
            source_type: XR_SHELL_SOURCE_DISPLAY_REGION,
            button_id: 0,
            active: true,
        }),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 150,
            source_type: XR_SHELL_SOURCE_DISPLAY_REGION,
            button_id: 0,
            active: false,
        }),
    );

    // 3) InputDeviceEvent: Windows VK 'A' (0x41 -> KEY_A), Android ENTER (66 -> KEY_ENTER), right mouse click
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::InputDevice(InputDeviceEvent::keyboard_event(
            InputDeviceType::KeyboardWindows,
            0x41,
            true,
        )),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::InputDevice(InputDeviceEvent::keyboard_event(
            InputDeviceType::KeyboardAndroid,
            66,
            true,
        )),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::InputDevice(InputDeviceEvent::mouse_button(2, true)),
    );

    wait_for_log_condition(&log, |events| {
        events.contains(&MockInputEvent::MotionAbs(phys_id.clone(), 400, 600))
            && events.contains(&MockInputEvent::Scroll(0, 3))
            && events.contains(&MockInputEvent::Scroll(-2, 0))
            && events.contains(&MockInputEvent::Key(KEY_A, true))
            && events.contains(&MockInputEvent::Key(KEY_ENTER, true))
            && events.contains(&MockInputEvent::Button(BTN_RIGHT, true))
    });

    // 4) Engage PCH State B -> must immediately trigger ReleaseAll to clear pre-PCH presses,
    //    AND under official S09 unified 3D cursor reflection, 90Hz headset MotionEvent / reflected
    //    InputDeviceEvent pass directly through to desktop_input without exiting PCH!
    struct ReadyDummyCapture;
    impl pico_agent::host_input_capture::CustomHostCaptureBackend for ReadyDummyCapture {}
    let (cap_tx, cap_rx) = std::sync::mpsc::channel();
    let capture = pico_agent::host_input_capture::HostInputCapture::spawn_custom(
        Box::new(ReadyDummyCapture),
        Arc::new(cap_tx),
    )
    .unwrap();
    core.set_host_input_capture(Some(capture));
    if let Ok(ready_ev) = cap_rx.recv_timeout(Duration::from_secs(1)) {
        core.handle_host_input_capture_event(ready_ev);
    }

    let release_count_before = log
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, MockInputEvent::ReleaseAll))
        .count();
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::PchActive(pico_protocol::messages::PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    wait_for_log_condition(&log, |events| {
        events
            .iter()
            .filter(|e| matches!(e, MockInputEvent::ReleaseAll))
            .count()
            > release_count_before
    });
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 200,
            display_id: phys_id.clone(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_DOWN,
            norm_x: 0.5,
            norm_y: 0.5,
            axis_type: 0,
            axis_value: 0,
        }),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::InputDevice(InputDeviceEvent::keyboard_uinput(KEY_A, false)),
    );
    wait_for_log_condition(&log, |events| {
        events.contains(&MockInputEvent::MotionAbs(phys_id.clone(), 500, 500))
            && events.contains(&MockInputEvent::Button(BTN_LEFT, true))
            && events.contains(&MockInputEvent::Key(KEY_A, false))
    });
    assert!(
        core.is_pch_control_engaged(),
        "90Hz reflected MotionEvent/InputDeviceEvent during State B must NOT exit PCH"
    );

    // 5) MouseCursorStyleEvent deduplication: Default -> Default (dup) -> Text -> Text (dup) -> Hand -> Unknown
    for style in [
        MouseCursorStyle::Default,
        MouseCursorStyle::Default,
        MouseCursorStyle::Text,
        MouseCursorStyle::Text,
        MouseCursorStyle::Hand,
        MouseCursorStyle::Unknown,
    ] {
        core.handle_desktop_cursor_style(DesktopCursorStyleUpdate {
            session_gen,
            display_id: phys_id.clone(),
            style,
        });
    }

    use tokio::io::AsyncReadExt as _;
    let mut emitted_styles = Vec::new();
    let mut wire_buf = BytesMut::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while emitted_styles.len() < 4 && Instant::now() < deadline {
        let mut tmp = [0u8; 512];
        if let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(100), peer_tcp.read(&mut tmp)).await
            && n > 0
        {
            wire_buf.extend_from_slice(&tmp[..n]);
            while let Ok(Some(mux)) = try_decode_mux_frame(&mut wire_buf) {
                if mux.channel == 1
                    && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::MouseCursorStyle(ev))) =
                        decode_ch1_event(&mux.payload)
                {
                    emitted_styles.push(ev.cursor_style);
                }
            }
        }
    }
    assert_eq!(
        emitted_styles,
        vec![
            MouseCursorStyle::Default.as_i32(),
            MouseCursorStyle::Text.as_i32(),
            MouseCursorStyle::Hand.as_i32(),
            MouseCursorStyle::Unknown.as_i32(),
        ]
    );

    // 6) Stopping wireless streaming must trigger another ReleaseAll
    let prev_releases = log
        .lock()
        .unwrap()
        .iter()
        .filter(|e| **e == MockInputEvent::ReleaseAll)
        .count();
    core.stop_all_wireless_streaming();
    wait_for_log_condition(&log, |events| {
        events
            .iter()
            .filter(|e| **e == MockInputEvent::ReleaseAll)
            .count()
            > prev_releases
    });
}

// =============================================================================
// 6. XCursor binary parser, pixel normalization, real theme read-only check & geometry fallback
// =============================================================================

fn make_solid_rect_rgba(
    w: u32,
    h: u32,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    rgba: [u8; 4],
) -> Vec<u8> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    for y in y0..=y1.min(h - 1) {
        for x in x0..=x1.min(w - 1) {
            let off = ((y * w + x) * 4) as usize;
            px[off..off + 4].copy_from_slice(&rgba);
        }
    }
    px
}

#[test]
fn xcursor_binary_parse_format_normalization_geometry_fallback_and_dedup() {
    // 1) Synthetic multi-size XCursor roundtrip (24x24 + 48x48)
    let mut bgra_24 = vec![0u8; 24 * 24 * 4];
    for y in 2..18 {
        for x in 2..(2 + (y - 1).min(12)) {
            let off = (y * 24 + x) * 4;
            bgra_24[off] = 200; // B
            bgra_24[off + 1] = 200; // G
            bgra_24[off + 2] = 200; // R
            bgra_24[off + 3] = 255; // A
        }
    }
    let mut bgra_48 = vec![0u8; 48 * 48 * 4];
    for y in 4..36 {
        for x in 4..(4 + (y - 2).min(24)) {
            let off = (y * 48 + x) * 4;
            bgra_48[off] = 200;
            bgra_48[off + 1] = 200;
            bgra_48[off + 2] = 200;
            bgra_48[off + 3] = 255;
        }
    }
    let encoded = encode_test_xcursor_bytes(&[
        XCursorImage {
            nominal_size: 24,
            width: 24,
            height: 24,
            xhot: 2,
            yhot: 2,
            delay_ms: 0,
            bgra_premul: bgra_24.clone(),
        },
        XCursorImage {
            nominal_size: 48,
            width: 48,
            height: 48,
            xhot: 4,
            yhot: 4,
            delay_ms: 0,
            bgra_premul: bgra_48.clone(),
        },
    ]);
    let parsed = parse_xcursor_bytes(&encoded).expect("parse synthetic Xcur");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].width, 24);
    assert_eq!(parsed[1].width, 48);

    // 2) Straight vs Premultiplied and BGRA vs RGBA produce identical normalized RGBA
    let semi_bgra_straight = CursorBitmapSample {
        width: 2,
        height: 1,
        stride: 8,
        hotspot_x: 0,
        hotspot_y: 0,
        format: CursorPixelFormat::BgraStraight,
        // pixel 0: B=100, G=200, R=255, A=128 -> premul RGBA: (128, 100, 50, 128); pixel 1: A=0 dirty RGB
        pixels: vec![100, 200, 255, 128, 99, 88, 77, 0],
    };
    let semi_rgba_premul = CursorBitmapSample {
        width: 2,
        height: 1,
        stride: 8,
        hotspot_x: 0,
        hotspot_y: 0,
        format: CursorPixelFormat::RgbaPremul,
        pixels: vec![128, 100, 50, 128, 0, 0, 0, 0],
    };
    assert_eq!(
        normalize_cursor_to_premul_rgba(&semi_bgra_straight),
        normalize_cursor_to_premul_rgba(&semi_rgba_premul)
    );

    // 3) Theme classifier exact + fractional scale match
    let mut clf = CursorStyleClassifier::empty();
    for img in &parsed {
        clf.register_xcursor_image(img, MouseCursorStyle::Default);
    }
    assert_eq!(
        clf.classify_observation(&CursorObservation::Bitmap(CursorBitmapSample {
            width: 24,
            height: 24,
            stride: 96,
            hotspot_x: 2,
            hotspot_y: 2,
            format: CursorPixelFormat::BgraPremul,
            pixels: bgra_24,
        })),
        MouseCursorStyle::Default
    );
    assert_eq!(
        clf.classify_observation(&CursorObservation::Hidden),
        MouseCursorStyle::Unknown
    );

    // 4) Deterministic geometric fallback classifier for custom app-drawn cursors
    let empty_px = vec![0u8; 24 * 24 * 4];
    assert_eq!(
        classify_cursor_geometry(24, 24, 0, 0, &empty_px),
        MouseCursorStyle::Unknown
    );

    // Thin vertical I-beam (top/bottom serif + thin stem)
    let mut ibeam = make_solid_rect_rgba(24, 24, 11, 2, 12, 21, [255, 255, 255, 255]);
    for x in 8..=15 {
        for y in [2usize, 21usize] {
            let off = (y * 24 + x) * 4;
            ibeam[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
    }
    assert_eq!(
        classify_cursor_geometry(24, 24, 11, 11, &ibeam),
        MouseCursorStyle::Text
    );

    // Wide horizontal bar -> ResizeHorizontal
    let hbar = make_solid_rect_rgba(24, 24, 2, 10, 21, 13, [255, 255, 255, 255]);
    assert_eq!(
        classify_cursor_geometry(24, 24, 12, 12, &hbar),
        MouseCursorStyle::ResizeHorizontal
    );

    // Crosshair (+ shape)
    let mut cross = vec![0u8; 24 * 24 * 4];
    for i in 2..=21 {
        let h_off = (12 * 24 + i) * 4;
        let v_off = (i * 24 + 12) * 4;
        cross[h_off..h_off + 4].copy_from_slice(&[255, 255, 255, 255]);
        cross[v_off..v_off + 4].copy_from_slice(&[255, 255, 255, 255]);
    }
    assert_eq!(
        classify_cursor_geometry(24, 24, 12, 12, &cross),
        MouseCursorStyle::Crosshair
    );

    // NW-SE diagonal line
    let mut nwse = vec![0u8; 24 * 24 * 4];
    for i in 3..=20 {
        let off = (i * 24 + i) * 4;
        nwse[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
    }
    assert_eq!(
        classify_cursor_geometry(24, 24, 12, 12, &nwse),
        MouseCursorStyle::ResizeDiagonalNwse
    );

    // NE-SW diagonal line
    let mut nesw = vec![0u8; 24 * 24 * 4];
    for i in 3..=20 {
        let off = (i * 24 + (23 - i)) * 4;
        nesw[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
    }
    assert_eq!(
        classify_cursor_geometry(24, 24, 12, 12, &nesw),
        MouseCursorStyle::ResizeDiagonalNesw
    );

    // Bounded cache eviction check (> 256 unique custom bitmaps)
    let mut cache_clf = CursorStyleClassifier::empty();
    for i in 0..300u32 {
        let mut px = make_solid_rect_rgba(16, 16, 1, 1, 10, 10, [255, 255, 255, 255]);
        px[0] = (i & 0xff) as u8;
        px[1] = ((i >> 8) & 0xff) as u8;
        px[3] = 255;
        let _ = cache_clf.classify_bitmap(&CursorBitmapSample {
            width: 16,
            height: 16,
            stride: 64,
            hotspot_x: 1,
            hotspot_y: 1,
            format: CursorPixelFormat::RgbaPremul,
            pixels: px,
        });
    }
    assert!(cache_clf.cache_len() <= 256);

    // 5) Deduplicator behavior
    let mut dedup = CursorStyleDeduplicator::new();
    assert_eq!(
        dedup.observe(MouseCursorStyle::Default),
        Some(MouseCursorStyle::Default)
    );
    assert_eq!(dedup.observe(MouseCursorStyle::Default), None);
    assert_eq!(
        dedup.observe(MouseCursorStyle::Text),
        Some(MouseCursorStyle::Text)
    );
    dedup.reset();
    assert_eq!(
        dedup.observe(MouseCursorStyle::Text),
        Some(MouseCursorStyle::Text)
    );
}

#[test]
fn xcursor_read_only_host_adwaita_theme_classification() {
    let adwaita_dir = Path::new("/usr/share/icons/Adwaita/cursors");
    if !adwaita_dir.is_dir() {
        return;
    }

    let mut clf = CursorStyleClassifier::empty();
    let (files, images) = clf.load_cursors_dir(adwaita_dir);
    assert!(
        files >= 8,
        "expected at least 8 standard cursors in Adwaita, got {files}"
    );
    assert!(images >= files);

    let checks = [
        ("default", MouseCursorStyle::Default),
        ("text", MouseCursorStyle::Text),
        ("crosshair", MouseCursorStyle::Crosshair),
        ("pointer", MouseCursorStyle::Hand),
        ("ew-resize", MouseCursorStyle::ResizeHorizontal),
        ("ns-resize", MouseCursorStyle::ResizeVertical),
        ("nwse-resize", MouseCursorStyle::ResizeDiagonalNwse),
        ("nesw-resize", MouseCursorStyle::ResizeDiagonalNesw),
        ("grab", MouseCursorStyle::Grab),
        ("grabbing", MouseCursorStyle::Grabbing),
        ("not-allowed", MouseCursorStyle::NotAllowed),
    ];

    for (name, expected_style) in checks {
        let path = adwaita_dir.join(name);
        if !path.exists() {
            continue;
        }
        let raw = fs::read(&path).expect("read Adwaita cursor file");
        let parsed = parse_xcursor_bytes(&raw).expect("parse Adwaita cursor file");
        assert!(!parsed.is_empty(), "Adwaita cursor {name} had no images");
        for img in parsed {
            let classified = clf.classify_bitmap(&CursorBitmapSample {
                width: img.width,
                height: img.height,
                stride: img.width * 4,
                hotspot_x: img.xhot as i32,
                hotspot_y: img.yhot as i32,
                format: CursorPixelFormat::BgraPremul,
                pixels: img.bgra_premul,
            });
            assert_eq!(
                classified, expected_style,
                "Adwaita cursor '{name}' ({}x{}) misclassified as {classified:?}",
                img.width, img.height
            );
        }
    }
}

#[test]
fn portal_cursor_mode_selection_and_meta_cursor_pod_encoding() {
    // Embedded + Metadata + Hidden (7): paint_cursors=true keeps Embedded (2); paint_cursors=false with observer uses Metadata (4)
    assert_eq!(select_portal_cursor_mode(7, true, true), 2);
    assert_eq!(select_portal_cursor_mode(7, false, true), 4);
    assert_eq!(select_portal_cursor_mode(7, false, false), 1);

    // Only Hidden + Embedded (3): never returns unsupported Metadata (4)
    assert_eq!(select_portal_cursor_mode(3, true, true), 2);
    assert_eq!(select_portal_cursor_mode(3, false, true), 1);

    // Only Metadata (4): safely selects Metadata
    assert_eq!(select_portal_cursor_mode(4, true, true), 4);

    let pod_bytes = build_pipewire_meta_cursor_param_pod().expect("serialize MetaCursor pod");
    assert!(!pod_bytes.is_empty());
}
