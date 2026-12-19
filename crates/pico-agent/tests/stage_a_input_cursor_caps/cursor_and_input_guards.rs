use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pico_agent::capabilities::PhysicalDisplayInfo;
use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
use pico_agent::cursor_style::MultiDisplayCursorStyleTracker;
use pico_agent::daemon_core::{DaemonCore, DesktopCursorStyleUpdate};
use pico_agent::desktop_input::{
    DesktopInputBackend, DesktopInputInjector, DesktopInputTier, DisplayTargetGeometry,
};
use pico_agent::protocol_session::{TransportInboundEvent, attach_tcp_stream, generate_prc1_token};
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event};
use pico_protocol::frame::try_decode_mux_frame;
use pico_protocol::input::MouseCursorStyle;
use pico_protocol::input::evdev::{BTN_LEFT, KEY_A};
use pico_protocol::messages::{InputDeviceEvent, MOTION_ACTION_HOVER_MOVE, MotionEvent};
use tokio::sync::mpsc;

#[tokio::test]
async fn multi_display_cursor_style_out_of_order_hidden_and_virtual_display_cleanup() {
    // Part A: Pure unit test of MultiDisplayCursorStyleTracker state transitions.
    let mut tracker = MultiDisplayCursorStyleTracker::new();
    // 1) A reports Default -> emits Default
    assert_eq!(
        tracker.observe("phys_a", MouseCursorStyle::Default),
        Some(MouseCursorStyle::Default)
    );
    // 2) B arrives FIRST reporting Text -> emits Text
    assert_eq!(
        tracker.observe("virt_b", MouseCursorStyle::Text),
        Some(MouseCursorStyle::Text)
    );
    // 3) A arrives LATE reporting Hidden (Unknown) -> MUST stay Text, NEVER emit Unknown(0)!
    assert_eq!(tracker.observe("phys_a", MouseCursorStyle::Unknown), None);
    assert_eq!(tracker.last_emitted(), Some(MouseCursorStyle::Text));
    assert_eq!(tracker.active_display(), Some("virt_b"));
    // 4) B reports Hidden -> now ALL displays are Hidden -> emits Unknown(0)!
    assert_eq!(
        tracker.observe("virt_b", MouseCursorStyle::Unknown),
        Some(MouseCursorStyle::Unknown)
    );
    // 5) Virtual display B acquires cursor (Hand), then B is closed -> clears B & emits Unknown(0).
    assert_eq!(
        tracker.observe("virt_b", MouseCursorStyle::Hand),
        Some(MouseCursorStyle::Hand)
    );
    assert_eq!(
        tracker.remove_display("virt_b"),
        Some(MouseCursorStyle::Unknown)
    );
    assert_eq!(tracker.tracked_display_count(), 1);
    assert_eq!(tracker.active_display(), None);

    // Part B: Full DaemonCore Ch1 wire verification (out-of-order Hidden + virtual display removal).
    let shm_name = format!("pico-stage-a-p12-cur-{}", std::process::id());
    let shm = Arc::new(TrackingShmWriter::create(&shm_name).expect("create TrackingShmWriter"));
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (mut peer_tcp, (agent_tcp, peer_addr)) =
        tokio::try_join!(tokio::net::TcpStream::connect(addr), listener.accept(),).unwrap();

    let (inbound_tx, _inbound_rx) = mpsc::channel::<TransportInboundEvent>(64);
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
    let grant = core.media_gate.grant();
    let session_gen = grant.generation();
    let mut session = AuthorizedSession::new(
        "PICO 4 Ultra".to_owned(),
        "127.0.0.1".to_owned(),
        grant,
        Arc::clone(&shm),
    )
    .with_physical_displays(vec![PhysicalDisplayInfo::headless_fallback()]);
    session.video_streaming_active = true;
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    // A -> Arrow(1), B -> Text(2), A late Hidden -> suppressed, B Hidden -> Unknown(0),
    // B -> Hand(4), close virt_b -> Unknown(0).
    core.handle_desktop_cursor_style(DesktopCursorStyleUpdate {
        session_gen,
        display_id: "phys_a".to_owned(),
        style: MouseCursorStyle::Default,
    });
    core.handle_desktop_cursor_style(DesktopCursorStyleUpdate {
        session_gen,
        display_id: "virt_b".to_owned(),
        style: MouseCursorStyle::Text,
    });
    core.handle_desktop_cursor_style(DesktopCursorStyleUpdate {
        session_gen,
        display_id: "phys_a".to_owned(),
        style: MouseCursorStyle::Unknown,
    });
    core.handle_desktop_cursor_style(DesktopCursorStyleUpdate {
        session_gen,
        display_id: "virt_b".to_owned(),
        style: MouseCursorStyle::Unknown,
    });
    core.handle_desktop_cursor_style(DesktopCursorStyleUpdate {
        session_gen,
        display_id: "virt_b".to_owned(),
        style: MouseCursorStyle::Hand,
    });
    core.remove_desktop_cursor_display("virt_b");

    use tokio::io::AsyncReadExt as _;
    let mut emitted_styles = Vec::new();
    let mut wire_buf = BytesMut::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while emitted_styles.len() < 5 && Instant::now() < deadline {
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
            MouseCursorStyle::Unknown.as_i32(),
            MouseCursorStyle::Hand.as_i32(),
            MouseCursorStyle::Unknown.as_i32(),
        ],
        "late Hidden from display A must NOT emit Unknown(0) while display B is visible"
    );
}

#[test]
fn desktop_input_queue_preserves_abs_rel_display_order_and_drops_stale_presses_keeping_releases() {
    #[derive(Clone, Debug, PartialEq)]
    enum Ev {
        Displays(usize),
        Abs(String, i32, i32),
        Rel(i32, i32),
        Btn(u32, bool),
        Key(u16, bool),
        ReleaseAll,
    }

    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(Some(gate_rx)));
    let log = Arc::new(Mutex::new(Vec::<Ev>::new()));

    struct BlockingMock {
        gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
        log: Arc<Mutex<Vec<Ev>>>,
    }
    impl DesktopInputBackend for BlockingMock {
        fn tier(&self) -> DesktopInputTier {
            DesktopInputTier::Custom
        }
        fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
            if let Some(rx) = self.gate_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(3));
            }
            self.log.lock().unwrap().push(Ev::Displays(displays.len()));
        }
        fn motion_absolute(&mut self, id: &str, x: f32, y: f32) -> Result<(), String> {
            self.log.lock().unwrap().push(Ev::Abs(
                id.to_owned(),
                (x * 100.0).round() as i32,
                (y * 100.0).round() as i32,
            ));
            Ok(())
        }
        fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
            self.log
                .lock()
                .unwrap()
                .push(Ev::Rel(dx.round() as i32, dy.round() as i32));
            Ok(())
        }
        fn pointer_button(&mut self, btn: u32, pressed: bool) -> Result<(), String> {
            self.log.lock().unwrap().push(Ev::Btn(btn, pressed));
            Ok(())
        }
        fn pointer_scroll(&mut self, _: f32, _: f32) -> Result<(), String> {
            Ok(())
        }
        fn key(&mut self, k: u16, pressed: bool) -> Result<(), String> {
            self.log.lock().unwrap().push(Ev::Key(k, pressed));
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), String> {
            self.log.lock().unwrap().push(Ev::ReleaseAll);
            Ok(())
        }
    }

    // Part A: MotionAbsolute -> MotionRelative -> UpdateDisplays order preserved strictly.
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let l = Arc::new(Mutex::new(Vec::new()));
        let mut inj = DesktopInputInjector::with_backend(Box::new(BlockingMock {
            gate_rx: Arc::new(Mutex::new(Some(rx))),
            log: Arc::clone(&l),
        }));
        // Block worker on initial UpdateDisplays(1)
        inj.update_displays(vec![DisplayTargetGeometry {
            display_id: "DP-1".to_owned(),
            connector_name: "DP-1".to_owned(),
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        }]);
        thread::sleep(Duration::from_millis(30));
        // Enqueue droppable MotionAbsolute, then droppable MotionRelative, then UpdateDisplays(2).
        inj.handle_motion_event(&MotionEvent {
            display_id: "DP-1".to_owned(),
            action: MOTION_ACTION_HOVER_MOVE,
            norm_x: 0.25,
            norm_y: 0.75,
            axis_type: 0,
            axis_value: 0,
            hmd_timestamp_ms: 0,
            source_or_tool_type: 0,
        });
        inj.handle_input_device_event(&InputDeviceEvent::mouse_move_relative(10.0, -5.0));
        inj.update_displays(vec![
            DisplayTargetGeometry {
                display_id: "DP-1".to_owned(),
                connector_name: "DP-1".to_owned(),
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "DP-2".to_owned(),
                connector_name: "DP-2".to_owned(),
                origin_x: 1920,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
        ]);
        tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while l.lock().unwrap().len() < 4 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        inj.shutdown();
        let evs = l.lock().unwrap();
        let idx_abs = evs
            .iter()
            .position(|e| *e == Ev::Abs("DP-1".to_owned(), 25, 75))
            .expect("MotionAbsolute must NOT be overwritten by following MotionRelative");
        let idx_rel = evs
            .iter()
            .position(|e| *e == Ev::Rel(10, -5))
            .expect("MotionRelative must arrive");
        let idx_upd2 = evs
            .iter()
            .position(|e| *e == Ev::Displays(2))
            .expect("UpdateDisplays(2) must arrive");
        assert!(
            idx_abs < idx_rel && idx_rel < idx_upd2,
            "expected Abs < Rel < UpdateDisplays(2), got {:?}",
            *evs
        );
    }

    // Part B: Stale presses & motion queued during a blocking prompt (>120ms) are dropped,
    // while releases, ReleaseAll, and UpdateDisplays are ALWAYS preserved!
    let mut inj = DesktopInputInjector::with_backend_and_stale_timeout(
        Box::new(BlockingMock {
            gate_rx,
            log: Arc::clone(&log),
        }),
        Duration::from_millis(120),
    );
    inj.update_displays(vec![DisplayTargetGeometry {
        display_id: "DP-1".to_owned(),
        connector_name: "DP-1".to_owned(),
        origin_x: 0,
        origin_y: 0,
        width: 1920,
        height: 1080,
    }]);
    thread::sleep(Duration::from_millis(25));
    // Queue events while worker is blocked simulating a Portal prompt:
    inj.handle_input_device_event(&InputDeviceEvent::mouse_button(1, true));
    inj.handle_input_device_event(&InputDeviceEvent::keyboard_uinput(KEY_A, true));
    inj.handle_input_device_event(&InputDeviceEvent::mouse_button(1, false));
    inj.handle_input_device_event(&InputDeviceEvent::keyboard_uinput(KEY_A, false));
    inj.release_all_pressed();
    // Wait past the 120ms stale threshold before releasing the simulated prompt gate:
    thread::sleep(Duration::from_millis(180));
    gate_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !log.lock().unwrap().contains(&Ev::ReleaseAll) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    inj.shutdown();

    let evs = log.lock().unwrap();
    assert!(
        !evs.contains(&Ev::Btn(BTN_LEFT, true)),
        "stale button press queued during blocking prompt must be discarded: {:?}",
        *evs
    );
    assert!(
        !evs.contains(&Ev::Key(KEY_A, true)),
        "stale key press queued during blocking prompt must be discarded: {:?}",
        *evs
    );
    assert!(
        evs.contains(&Ev::Btn(BTN_LEFT, false)),
        "button release MUST always be preserved even when old: {:?}",
        *evs
    );
    assert!(
        evs.contains(&Ev::Key(KEY_A, false)),
        "key release MUST always be preserved even when old: {:?}",
        *evs
    );
    assert!(
        evs.contains(&Ev::ReleaseAll),
        "ReleaseAll MUST always be preserved: {:?}",
        *evs
    );
}
