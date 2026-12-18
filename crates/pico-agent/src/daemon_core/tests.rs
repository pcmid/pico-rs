use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pico_ipc::control::{
    ActiveStreamingMode, ControlCommand, HostCapabilities, StreamingTelemetryView,
    VirtualDisplayDesc,
};
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, encode_ch1_mux_frame};
use pico_protocol::frame::{MuxFrame, try_decode_mux_frame};
use pico_protocol::messages::{
    CloseDisplayRequest, ConnectionType, DesktopStreamingHmdEvent, DisconnectFromPeerDeviceRequest,
    InputDeviceEvent, MOTION_ACTION_HOVER_ENTER, MOTION_ACTION_HOVER_EXIT,
    MOTION_ACTION_HOVER_MOVE, MOTION_ACTION_MOVE, PchActiveEvent, PchRequestEvent,
    SessionActionType, SetStreamingSessionParamResponse, SteamVrState,
};
use tokio::net::{TcpListener, TcpStream};

use super::session_state::NegotiatedDesktopTrack;
use super::*;
use crate::capabilities::PhysicalDisplayInfo;
use crate::connection_slot::{AuthorizedSession, ConnectionSlot};
use crate::desktop_input::{DesktopInputInjector, DisplayTargetGeometry};
use crate::host_input_capture::{HostInputCapture, HostInputCaptureEvent};
use crate::protocol_session::{
    ActiveTransportHandle, MockOutboundReceiver, TransportInboundEvent, attach_tcp_stream,
};

fn make_hmd_link_telemetry_frame(ch: u8) -> MuxFrame {
    let ev = Ch1EventEnvelope::Auth(AuthCh1Event::DesktopStreamingHmd(
        DesktopStreamingHmdEvent {
            wireless_channel: "149".to_owned(),
            wireless_rssi: "-48".to_owned(),
            wireless_speed: "1201".to_owned(),
            wireless_frequency: "5745".to_owned(),
            usb_type: "USB 3.2".to_owned(),
            usb_speed: "5 Gbps".to_owned(),
            display_names: vec!["DP-2".to_owned()],
            display_id: vec!["pico_phys_0".to_owned()],
        },
    ));
    let raw = encode_ch1_mux_frame(ch, &ev).expect("encode DesktopStreamingHmdEvent");
    let mut buf = BytesMut::from(raw.as_ref());
    try_decode_mux_frame(&mut buf)
        .expect("decode mux")
        .expect("complete mux frame")
}

fn make_disconnect_request_frame(ch: u8) -> MuxFrame {
    let ev = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(Box::new(
        DisconnectFromPeerDeviceRequest {
            hmd_device_info: None,
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            reason: None,
        },
    )));
    let raw = encode_ch1_mux_frame(ch, &ev).expect("encode DisconnectRequest");
    let mut buf = BytesMut::from(raw.as_ref());
    try_decode_mux_frame(&mut buf)
        .expect("decode mux")
        .expect("complete mux frame")
}

fn assert_link_telemetry_cleared(st: &StreamingTelemetryView, context: &str) {
    assert_eq!(st.wired_bandwidth, None, "{context}: wired_bandwidth");
    assert_eq!(st.wifi_band, None, "{context}: wifi_band");
    assert_eq!(st.wifi_channel, None, "{context}: wifi_channel");
    assert_eq!(st.wifi_link_speed, None, "{context}: wifi_link_speed");
    assert_eq!(st.wifi_rssi_dbm, None, "{context}: wifi_rssi_dbm");
    assert_eq!(st.wifi_rssi_raw, None, "{context}: wifi_rssi_raw");
}

#[tokio::test(flavor = "current_thread")]
async fn hmd_link_telemetry_clears_on_disconnect_request_and_transport_preemption() {
    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!(
            "pico-link-telemetry-clear-test-{}",
            std::process::id()
        ))
        .expect("create test tracking shm"),
    );
    let (mut core, state_rx) = DaemonCore::new(Arc::clone(&shm_writer));

    let conn_1 = core.allocate_conn_id();
    core.channel_table
        .register_switch_control(1, &[2])
        .expect("register ch1 control");
    let grant_1 = core.media_gate.grant();
    let session_1 = AuthorizedSession::new(
        "HMD-A".to_owned(),
        "192.168.51.16".to_owned(),
        grant_1,
        Arc::clone(&shm_writer),
    );
    core.replace_connection(ConnectionSlot::Authorized {
        conn_id: conn_1,
        session: session_1,
    });

    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id: conn_1,
        frame: make_hmd_link_telemetry_frame(1),
    });
    let populated = core.build_current_state_view().streaming_telemetry;
    assert_eq!(populated.wifi_band.as_deref(), Some("5 GHz"));
    assert_eq!(populated.wifi_channel.as_deref(), Some("149"));
    assert_eq!(populated.wifi_link_speed.as_deref(), Some("1201 Mbps"));
    assert_eq!(populated.wifi_rssi_dbm, Some(-48));
    assert_eq!(
        populated.wired_bandwidth.as_deref(),
        Some("USB 3.2 · 5 Gbps")
    );

    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id: conn_1,
        frame: make_disconnect_request_frame(1),
    });
    assert!(matches!(core.connection, ConnectionSlot::Ch1Idle { .. }));
    assert_link_telemetry_cleared(
        &core.build_current_state_view().streaming_telemetry,
        "after DisconnectRequest (build_current_state_view)",
    );
    assert_link_telemetry_cleared(
        &state_rx.borrow().streaming_telemetry,
        "after DisconnectRequest (published snapshot)",
    );

    let conn_2 = core.allocate_conn_id();
    core.channel_table
        .register_switch_control(1, &[2])
        .expect("re-register ch1 control");
    let grant_2 = core.media_gate.grant();
    let session_2 = AuthorizedSession::new(
        "HMD-B".to_owned(),
        "192.168.51.17".to_owned(),
        grant_2,
        Arc::clone(&shm_writer),
    );
    core.replace_connection(ConnectionSlot::Authorized {
        conn_id: conn_2,
        session: session_2,
    });
    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id: conn_2,
        frame: make_hmd_link_telemetry_frame(1),
    });
    let populated_b = core.build_current_state_view().streaming_telemetry;
    assert_eq!(populated_b.wifi_band.as_deref(), Some("5 GHz"));
    assert_eq!(populated_b.wifi_rssi_dbm, Some(-48));
    assert_eq!(
        populated_b.wired_bandwidth.as_deref(),
        Some("USB 3.2 · 5 Gbps")
    );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind tcp listener");
    let addr = listener.local_addr().expect("listener addr");
    let (client_res, accept_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
    let _client = client_res.expect("connect preempting tcp client");
    let (server_stream, peer_addr) = accept_res.expect("accept preempting tcp server");
    let conn_3 = core.allocate_conn_id();
    let (inbound_tx, _inbound_rx) = mpsc::channel::<TransportInboundEvent>(8);
    let transport_3 = attach_tcp_stream(
        conn_3,
        server_stream,
        peer_addr,
        [0x22; 8],
        false,
        Duration::from_secs(60),
        inbound_tx,
    );
    core.attach_new_transport(transport_3);

    assert!(matches!(
        core.connection,
        ConnectionSlot::HandshakingCh0 { .. }
    ));
    assert_link_telemetry_cleared(
        &core.build_current_state_view().streaming_telemetry,
        "after attach_new_transport preemption (build_current_state_view)",
    );
    assert_link_telemetry_cleared(
        &state_rx.borrow().streaming_telemetry,
        "after attach_new_transport preemption (published snapshot)",
    );

    let grant_3 = core.media_gate.grant();
    let session_3 = AuthorizedSession::new(
        "HMD-C".to_owned(),
        peer_addr.ip().to_string(),
        grant_3,
        Arc::clone(&shm_writer),
    );
    core.replace_connection(ConnectionSlot::Authorized {
        conn_id: conn_3,
        session: session_3,
    });
    assert_link_telemetry_cleared(
        &core.build_current_state_view().streaming_telemetry,
        "new authorized session before telemetry report",
    );
}

fn make_test_physical_display(id: &str, main_display: bool) -> PhysicalDisplayInfo {
    PhysicalDisplayInfo {
        display_id: id.to_owned(),
        connector_name: format!("DP-{id}"),
        display_name: format!("Monitor {id}"),
        native_width: 1920,
        native_height: 1080,
        logical_width: 1920,
        logical_height: 1080,
        stream_width: 1920,
        stream_height: 1080,
        refresh_hz: 60,
        origin_x: 0,
        origin_y: 0,
        rotation_clockwise_degree: 0,
        main_display,
        modes: Vec::new(),
    }
}

#[test]
fn resolve_pch_cursor_screen_object_id_prefers_active_streaming_displays() {
    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-pch-screen-id-test-{}", std::process::id()))
            .expect("create test tracking shm"),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));

    let conn_id = core.allocate_conn_id();
    let grant = core.media_gate.grant();
    let mut session = AuthorizedSession::new(
        "HMD-Screen-Test".to_owned(),
        "127.0.0.1".to_owned(),
        grant,
        Arc::clone(&shm_writer),
    );
    session.physical_displays = vec![
        make_test_physical_display("1", true),
        make_test_physical_display("2", false),
    ];
    session.virtual_displays = vec![VirtualDisplayDesc {
        display_id: "3".to_owned(),
        width: 1920,
        height: 1080,
        frame_rate: 60,
        position_x: 3840,
        position_y: 0,
        rotation: 0,
    }];

    session.mark_display_streaming_started(&["2".to_owned()]);
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });
    assert_eq!(
        core.resolve_pch_cursor_screen_object_id(),
        2,
        "actively streaming secondary display must take priority over non-streaming main display"
    );

    if let ConnectionSlot::Authorized { session, .. } = &mut core.connection {
        session.active_streaming_displays.clear();
        session.mark_display_streaming_started(&["3".to_owned()]);
    }
    assert_eq!(
        core.resolve_pch_cursor_screen_object_id(),
        3,
        "actively streaming virtual display must take priority over non-streaming main display"
    );

    if let ConnectionSlot::Authorized { session, .. } = &mut core.connection {
        session.physical_displays = vec![
            make_test_physical_display("2", false),
            make_test_physical_display("4", true),
        ];
        session.active_streaming_displays.clear();
        session.mark_display_streaming_started(&["2".to_owned(), "4".to_owned()]);
    }
    assert_eq!(
        core.resolve_pch_cursor_screen_object_id(),
        4,
        "when main_display is also in active_streaming_displays, prefer main_display"
    );

    if let ConnectionSlot::Authorized { session, .. } = &mut core.connection {
        session.active_streaming_displays.clear();
        session.mark_display_streaming_started(&["0".to_owned(), "DP-1".to_owned()]);
    }
    assert_eq!(core.resolve_pch_cursor_screen_object_id(), 4);

    if let ConnectionSlot::Authorized { session, .. } = &mut core.connection {
        session.active_streaming_displays.clear();
        session.physical_displays = vec![make_test_physical_display("7", false)];
    }
    assert_eq!(core.resolve_pch_cursor_screen_object_id(), 7);

    if let ConnectionSlot::Authorized { session, .. } = &mut core.connection {
        session.physical_displays.clear();
    }
    assert_eq!(core.resolve_pch_cursor_screen_object_id(), 3);

    if let ConnectionSlot::Authorized { session, .. } = &mut core.connection {
        session.virtual_displays.clear();
    }
    assert_eq!(core.resolve_pch_cursor_screen_object_id(), 1);
}

#[derive(Default)]
struct StatefulMockCaptureLog {
    edge_push_armed: bool,
    active: bool,
    kbd_forward: bool,
    edge_push_history: Vec<bool>,
    enter_calls: Vec<bool>,
    exit_calls: Vec<bool>,
}

struct StatefulMockCaptureBackend {
    log: Arc<std::sync::Mutex<StatefulMockCaptureLog>>,
    held_btn: Option<InputDeviceEvent>,
    held_key: Option<InputDeviceEvent>,
}

impl crate::host_input_capture::CustomHostCaptureBackend for StatefulMockCaptureBackend {
    fn backend_name(&self) -> String {
        "Stateful Mock Evdev Capture".to_owned()
    }

    fn on_configure_edge_push(&mut self, enabled: bool) {
        let mut g = self.log.lock().unwrap();
        g.edge_push_armed = enabled;
        g.edge_push_history.push(enabled);
    }

    fn on_enter_pch(
        &mut self,
        keyboard_forward: bool,
        _sink: &dyn crate::host_input_capture::HostInputEventSink,
    ) {
        let mut g = self.log.lock().unwrap();
        g.active = true;
        g.kbd_forward = keyboard_forward;
        g.enter_calls.push(keyboard_forward);
    }

    fn on_set_keyboard_forward(
        &mut self,
        forward: bool,
        sink: &dyn crate::host_input_capture::HostInputEventSink,
    ) {
        let mut g = self.log.lock().unwrap();
        let was_on = g.kbd_forward;
        g.kbd_forward = forward;
        drop(g);
        if was_on && !forward {
            let mut released_keys = Vec::new();
            if let Some(key) = self.held_key.clone() {
                released_keys.push(key);
            }
            sink.emit(HostInputCaptureEvent::KeyboardForwardStopped { released_keys });
        }
    }

    fn on_exit_pch(
        &mut self,
        remote_initiated: bool,
        reason: crate::host_input_capture::HostCaptureDeactivateReason,
        sink: &dyn crate::host_input_capture::HostInputEventSink,
    ) {
        let mut g = self.log.lock().unwrap();
        let was_active = g.active;
        g.active = false;
        g.kbd_forward = false;
        g.exit_calls.push(remote_initiated);
        drop(g);
        if was_active {
            let mut released_buttons = Vec::new();
            let mut released_keys = Vec::new();
            if let Some(btn) = self.held_btn.clone() {
                released_buttons.push(btn);
            }
            if let Some(key) = self.held_key.clone() {
                released_keys.push(key);
            }
            sink.emit(HostInputCaptureEvent::Deactivated {
                reason,
                released_buttons,
                released_keys,
                emit_keyboard_reset: true,
                emit_pch_inactive: !remote_initiated,
            });
        }
    }
}

#[derive(Debug, PartialEq)]
enum RecordedTestDesktopOp {
    MotionAbs(String, i32, i32),
    MotionRel(i32, i32),
    Button(u32, bool),
    Scroll(i32, i32),
    ReleaseAll,
}

struct RecordingTestDesktopBackend {
    ops: Arc<std::sync::Mutex<Vec<RecordedTestDesktopOp>>>,
}

impl crate::desktop_input::DesktopInputBackend for RecordingTestDesktopBackend {
    fn tier(&self) -> crate::desktop_input::DesktopInputTier {
        crate::desktop_input::DesktopInputTier::Custom
    }
    fn update_displays(&mut self, _displays: &[DisplayTargetGeometry]) {}
    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedTestDesktopOp::MotionAbs(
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
            .push(RecordedTestDesktopOp::MotionRel(
                dx.round() as i32,
                dy.round() as i32,
            ));
        Ok(())
    }
    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedTestDesktopOp::Button(evdev_button, pressed));
        Ok(())
    }
    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        self.ops.lock().unwrap().push(RecordedTestDesktopOp::Scroll(
            (dx * 10.0).round() as i32,
            (dy * 10.0).round() as i32,
        ));
        Ok(())
    }
    fn key(&mut self, _evdev_key: u16, _pressed: bool) -> Result<(), String> {
        Ok(())
    }
    fn release_all(&mut self) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedTestDesktopOp::ReleaseAll);
        Ok(())
    }
}

fn drain_outbound_ch1_envelopes(rx: &mut MockOutboundReceiver) -> Vec<Ch1EventEnvelope> {
    let mut out = Vec::new();
    while let Ok(raw) = rx.try_recv() {
        let mut buf = bytes::BytesMut::from(raw.as_ref());
        if let Ok(Some(frame)) = pico_protocol::frame::try_decode_mux_frame(&mut buf)
            && frame.channel == 1
            && let Ok(env) = pico_protocol::ch1::decode_ch1_event(&frame.payload)
        {
            out.push(env);
        }
    }
    out
}

async fn pump_capture_events(
    core: &mut DaemonCore,
    rx: &std::sync::mpsc::Receiver<HostInputCaptureEvent>,
    wait: Duration,
) {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        let mut processed = false;
        while let Ok(ev) = rx.try_recv() {
            core.handle_host_input_capture_event(ev);
            processed = true;
        }
        if processed {
            tokio::time::sleep(Duration::from_millis(15)).await;
            while let Ok(ev) = rx.try_recv() {
                core.handle_host_input_capture_event(ev);
            }
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_mock_capture_cond(
    cap_log: &Arc<std::sync::Mutex<StatefulMockCaptureLog>>,
    pred: impl Fn(&StatefulMockCaptureLog) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if pred(&cap_log.lock().unwrap()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

struct PchTestHarness {
    core: DaemonCore,
    out_rx: MockOutboundReceiver,
    cap_log: Arc<std::sync::Mutex<StatefulMockCaptureLog>>,
    sink_rx: std::sync::mpsc::Receiver<HostInputCaptureEvent>,
    desktop_ops: Arc<std::sync::Mutex<Vec<RecordedTestDesktopOp>>>,
}

fn setup_authorized_core_for_pch_test(
    tag: &str,
    auto_km_reverse_control: bool,
    held_btn: Option<InputDeviceEvent>,
    held_key: Option<InputDeviceEvent>,
) -> PchTestHarness {
    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-{tag}-{}", std::process::id()))
            .expect("create test tracking shm"),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));
    core.config_store.connect_policy.auto_km_reverse_control = auto_km_reverse_control;
    core.host_capabilities
        .video_and_memory
        .available_encoder_backends
        .push(pico_ipc::control::VideoEncoderBackendKind::VulkanVideo);
    core.host_capabilities.video_and_memory.supported_codecs = vec![
        pico_ipc::control::VideoCodecCapability::H264,
        pico_ipc::control::VideoCodecCapability::Hevc,
    ];
    let desktop_ops = Arc::new(std::sync::Mutex::new(Vec::new()));
    core.set_desktop_input_injector(DesktopInputInjector::with_backend(Box::new(
        RecordingTestDesktopBackend {
            ops: Arc::clone(&desktop_ops),
        },
    )));

    let cap_log = Arc::new(std::sync::Mutex::new(StatefulMockCaptureLog::default()));
    let (sink_tx, sink_rx) = std::sync::mpsc::channel::<HostInputCaptureEvent>();
    let capture = HostInputCapture::spawn_custom(
        Box::new(StatefulMockCaptureBackend {
            log: Arc::clone(&cap_log),
            held_btn,
            held_key,
        }),
        Arc::new(sink_tx),
    )
    .expect("spawn stateful mock capture");
    core.set_host_input_capture(Some(capture));

    let conn_id = core.allocate_conn_id();
    let (transport, out_rx) = ActiveTransportHandle::mock_for_test(conn_id);
    core.active_transport = Some(transport);
    core.channel_table
        .register_switch_control(1, &[2])
        .expect("register ch1 control");
    let grant = core.media_gate.grant();
    let mut session = AuthorizedSession::new(
        "HMD-PCH-Unit".to_owned(),
        "127.0.0.1".to_owned(),
        grant,
        Arc::clone(&shm_writer),
    );
    session.physical_displays = vec![make_test_physical_display("123456789", true)];
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });
    PchTestHarness {
        core,
        out_rx,
        cap_log,
        sink_rx,
        desktop_ops,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn headset_pch_active_true_immediately_echoes_and_rejects_when_evdev_unavailable() {
    let PchTestHarness {
        mut core,
        mut out_rx,
        cap_log,
        sink_rx,
        ..
    } = setup_authorized_core_for_pch_test("pch-hmd-init", false, None, None);
    pump_capture_events(&mut core, &sink_rx, Duration::from_secs(2)).await;
    assert!(core.effective_desktop_paint_cursors());

    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert!(core.is_pch_control_engaged());
    assert!(!core.effective_desktop_paint_cursors());
    assert!(cap_log.lock().unwrap().active);
    assert!(!cap_log.lock().unwrap().kbd_forward);
    let sent = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        sent.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent { active: true, .. }))
        )),
        "headset-initiated PCHActiveEvent(true) must immediately echo PCHActiveEvent(true); got {sent:?}"
    );

    core.set_host_input_capture(None);
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    assert!(!core.is_pch_control_engaged());
    assert!(core.effective_desktop_paint_cursors());
    let rejected = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        rejected.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent {
                active: false,
                ..
            }))
        )),
        "when evdev capture is unavailable, PCHActiveEvent(true) must reply PCHActiveEvent(false); got {rejected:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn pch_exit_notifies_headset_when_last_desktop_stream_stops_or_closes() {
    let held_btn =
        InputDeviceEvent::mouse_button_evdev(pico_protocol::input::evdev::BTN_LEFT, false).unwrap();
    let held_key =
        InputDeviceEvent::keyboard_uinput(pico_protocol::input::evdev::KEY_LEFTCTRL, false);
    let PchTestHarness {
        mut core,
        mut out_rx,
        cap_log,
        sink_rx,
        ..
    } = setup_authorized_core_for_pch_test(
        "pch-stop-last-desktop",
        false,
        Some(held_btn.clone()),
        Some(held_key.clone()),
    );
    pump_capture_events(&mut core, &sink_rx, Duration::from_secs(2)).await;

    if let ConnectionSlot::Authorized { session, .. } = &mut core.connection {
        session.mark_display_streaming_started(&["123456789".to_owned()]);
        session.wireless.active_mode = ActiveStreamingMode::Desktop;
        session
            .wireless
            .desktop_tracks
            .push(NegotiatedDesktopTrack {
                track_id: "trk_1".to_owned(),
                display_id: "123456789".to_owned(),
                is_virtual: false,
                visible_width: 1920,
                visible_height: 1080,
                coded_width: 1920,
                coded_height: 1080,
                frame_rate: 60,
                bitrate_kbps: 15_000,
                pc_feedback_channel: 3,
                hmd_video_channel: Some(3),
            });
    }
    core.sync_host_input_capture_config();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(cap_log.lock().unwrap().edge_push_armed);

    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!core.effective_desktop_paint_cursors());
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    core.handle_auth_ch1(AuthCh1Event::StopDisplayStreamingRequest(
        pico_protocol::messages::StopDisplayStreamingRequest {
            request_id: "stop_1".to_owned(),
            reason_or_flag: 0,
            display_id: "123456789".to_owned(),
        },
    ));
    pump_capture_events(&mut core, &sink_rx, Duration::from_millis(200)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let sent = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        sent.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev))
                if *ev == InputDeviceEvent::keyboard_reset()
        )),
        "stopping last desktop stream during PCH must send keyboard_reset(); got {sent:?}"
    );
    assert!(
        sent.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
                active: false,
                cursor_screen_object_id,
                ..
            })) if *cursor_screen_object_id == 123456789
        )),
        "stopping last desktop stream during PCH must send PCHRequestEvent(active=false, screen_id!=0); got {sent:?}"
    );
    assert!(
        sent.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)) if *ev == held_btn
        )) && sent.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)) if *ev == held_key
        )),
        "stopping last desktop stream during PCH must drain held buttons/keys before reset; got {sent:?}"
    );
    assert!(core.effective_desktop_paint_cursors());
    assert!(!cap_log.lock().unwrap().edge_push_armed);
    assert!(!cap_log.lock().unwrap().active);

    if let ConnectionSlot::Authorized { session, .. } = &mut core.connection {
        session.virtual_displays.push(VirtualDisplayDesc {
            display_id: "234567890".to_owned(),
            width: 1920,
            height: 1080,
            frame_rate: 60,
            position_x: 1920,
            position_y: 0,
            rotation: 0,
        });
        session.mark_display_streaming_started(&["234567890".to_owned()]);
        session.wireless.active_mode = ActiveStreamingMode::Desktop;
        session
            .wireless
            .desktop_tracks
            .push(NegotiatedDesktopTrack {
                track_id: "trk_v".to_owned(),
                display_id: "234567890".to_owned(),
                is_virtual: true,
                visible_width: 1920,
                visible_height: 1080,
                coded_width: 1920,
                coded_height: 1080,
                frame_rate: 60,
                bitrate_kbps: 15_000,
                pc_feedback_channel: 3,
                hmd_video_channel: Some(3),
            });
        session.pch.exit_cooldown_until = None;
    }
    core.sync_host_input_capture_config();
    tokio::time::sleep(Duration::from_millis(30)).await;
    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    core.handle_auth_ch1(AuthCh1Event::CloseDisplayRequest(CloseDisplayRequest {
        request_id: "close_v".to_owned(),
        display_id: vec!["234567890".to_owned()],
    }));
    pump_capture_events(&mut core, &sink_rx, Duration::from_millis(200)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let sent_close = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        sent_close.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev))
                if *ev == InputDeviceEvent::keyboard_reset()
        )),
        "closing last desktop display during PCH must send keyboard_reset(); got {sent_close:?}"
    );
    assert!(
        sent_close.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
                active: false,
                cursor_screen_object_id,
                ..
            })) if *cursor_screen_object_id != 0
        )),
        "closing last desktop display during PCH must send PCHRequestEvent(active=false, screen_id!=0); got {sent_close:?}"
    );
    assert!(core.effective_desktop_paint_cursors());
    assert!(!cap_log.lock().unwrap().edge_push_armed);
    assert!(!cap_log.lock().unwrap().active);
}

#[tokio::test(flavor = "current_thread")]
async fn pch_exit_notifies_headset_on_policy_disable_and_vr_stereo_for_active_and_handshaking() {
    let PchTestHarness {
        mut core,
        mut out_rx,
        cap_log,
        sink_rx,
        ..
    } = setup_authorized_core_for_pch_test("pch-policy-vr-exit", true, None, None);
    pump_capture_events(&mut core, &sink_rx, Duration::from_secs(2)).await;
    assert!(!core.is_pch_control_engaged());
    assert!(!cap_log.lock().unwrap().active);
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    wait_mock_capture_cond(&cap_log, |g| g.active).await;
    assert!(core.is_pch_control_engaged());
    assert!(cap_log.lock().unwrap().active);
    let echoed = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(echoed.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent { active: true, .. }))
    )));

    core.execute_control_command(
        None,
        ControlCommand::UpdateConnectPolicy {
            confirm_wireless_connect: false,
            auto_connect: false,
            auto_km_reverse_control: false,
        },
    )
    .unwrap();
    pump_capture_events(&mut core, &sink_rx, Duration::from_millis(200)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let sent1 = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(sent1.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev))
            if *ev == InputDeviceEvent::keyboard_reset()
    )));
    assert!(sent1.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
            active: false,
            ..
        }))
    )));
    assert!(!cap_log.lock().unwrap().active);

    core.config_store.connect_policy.auto_km_reverse_control = true;
    if let Some(session) = core.authorized_session_mut() {
        session.pch.requested_by_pc = true;
        session.pch.host_input_capture_active = false;
    }
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    core.execute_control_command(
        None,
        ControlCommand::UpdateConnectPolicy {
            confirm_wireless_connect: false,
            auto_connect: false,
            auto_km_reverse_control: false,
        },
    )
    .unwrap();
    let sent2 = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        sent2.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev))
                if *ev == InputDeviceEvent::keyboard_reset()
        )),
        "disabling auto_km during handshake must immediately emit keyboard_reset(); got {sent2:?}"
    );
    assert!(
        sent2.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
                active: false,
                ..
            }))
        )),
        "disabling auto_km during handshake must immediately emit PCHRequestEvent(active=false); got {sent2:?}"
    );
    assert!(
        core.authorized_session()
            .unwrap()
            .pch
            .pending_deactivate_notify
            .is_none()
    );

    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(cap_log.lock().unwrap().active);
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        pico_protocol::messages::StartSteamVrStreamingRequest {
            request_id: "vr_1".to_owned(),
        },
    ));
    pump_capture_events(&mut core, &sink_rx, Duration::from_millis(200)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let sent3 = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        sent3.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev))
                if *ev == InputDeviceEvent::keyboard_reset()
        )),
        "entering VrStereo while PCH active must send keyboard_reset(); got {sent3:?}"
    );
    assert!(
        sent3.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
                active: false,
                ..
            }))
        )),
        "entering VrStereo while PCH active must send PCHRequestEvent(active=false); got {sent3:?}"
    );
    assert!(!cap_log.lock().unwrap().active);
    assert!(!cap_log.lock().unwrap().edge_push_armed);

    core.exit_vr_streaming_to_desktop().unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    if let Some(session) = core.authorized_session_mut() {
        session.pch.requested_by_pc = true;
        session.pch.host_input_capture_active = false;
    }

    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        pico_protocol::messages::StartSteamVrStreamingRequest {
            request_id: "vr_2".to_owned(),
        },
    ));
    let sent4 = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        sent4.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev))
                if *ev == InputDeviceEvent::keyboard_reset()
        )),
        "entering VrStereo during handshake must immediately send keyboard_reset(); got {sent4:?}"
    );
    assert!(
        sent4.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
                active: false,
                ..
            }))
        )),
        "entering VrStereo during handshake must immediately send PCHRequestEvent(active=false); got {sent4:?}"
    );
    assert!(
        core.authorized_session()
            .unwrap()
            .pch
            .pending_deactivate_notify
            .is_none()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn edge_push_armed_only_during_desktop_streaming_state_a_and_disarmed_in_vr_or_idle() {
    let PchTestHarness {
        mut core,
        mut out_rx,
        cap_log,
        sink_rx,
        ..
    } = setup_authorized_core_for_pch_test("pch-edge-arm", false, None, None);
    pump_capture_events(&mut core, &sink_rx, Duration::from_secs(2)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !cap_log.lock().unwrap().edge_push_armed,
        "Idle without desktop streaming must keep edge push disarmed"
    );

    if let Some(session) = core.authorized_session_mut() {
        session.wireless.active_mode = ActiveStreamingMode::Desktop;
    }
    core.sync_host_input_capture_config();
    wait_mock_capture_cond(&cap_log, |g| g.edge_push_armed).await;
    assert!(
        cap_log.lock().unwrap().edge_push_armed,
        "Desktop streaming in State A must arm passive outer-edge push"
    );

    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        pico_protocol::messages::StartSteamVrStreamingRequest {
            request_id: "vr_enter_1".to_owned(),
        },
    ));
    wait_mock_capture_cond(&cap_log, |g| !g.edge_push_armed).await;
    assert!(!cap_log.lock().unwrap().edge_push_armed);

    let _ = core.exit_vr_streaming_to_desktop();
    let tr_req_id = drain_outbound_ch1_envelopes(&mut out_rx)
        .into_iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::Transition.as_i32() =>
            {
                Some(r.request_id)
            }
            _ => None,
        })
        .expect("Transition request_id");
    core.handle_auth_ch1(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
        SetStreamingSessionParamResponse {
            request_id: tr_req_id,
            action_type: SessionActionType::Transition.as_i32(),
            session_param: None,
        },
    )));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!cap_log.lock().unwrap().edge_push_armed);
}

#[tokio::test(flavor = "current_thread")]
async fn session_disconnect_paths_with_auto_km_and_active_pch_never_emit_pch_exit_or_leave_armed() {
    for (idx, mode) in [
        "teardown_closed_transport",
        "disconnect_request",
        "trigger_user_disconnect",
        "attach_new_transport",
    ]
    .iter()
    .enumerate()
    {
        let PchTestHarness {
            mut core,
            mut out_rx,
            cap_log,
            sink_rx,
            ..
        } = setup_authorized_core_for_pch_test(&format!("pch-disc-{idx}"), true, None, None);
        pump_capture_events(&mut core, &sink_rx, Duration::from_secs(2)).await;
        assert!(!cap_log.lock().unwrap().active);
        core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }));
        wait_mock_capture_cond(&cap_log, |g| g.active).await;
        assert!(cap_log.lock().unwrap().active);
        let _ = drain_outbound_ch1_envelopes(&mut out_rx);
        cap_log.lock().unwrap().edge_push_history.clear();

        let conn_id = core.connection.conn_id().unwrap();
        match *mode {
            "teardown_closed_transport" => {
                core.teardown_closed_transport(conn_id, "eof");
            }
            "disconnect_request" => {
                core.handle_pre_auth_ch1(
                    conn_id,
                    PreAuthCh1Event::DisconnectRequest(Box::new(
                        pico_protocol::messages::DisconnectFromPeerDeviceRequest {
                            hmd_device_info: None,
                            external_device_info: None,
                            connection_type: ConnectionType::Tcp.as_i32(),
                            reason: None,
                        },
                    )),
                );
            }
            "trigger_user_disconnect" => {
                core.trigger_user_disconnect().unwrap();
            }
            "attach_new_transport" => {
                let next_conn = core.allocate_conn_id();
                let (next_transport, _next_rx) = ActiveTransportHandle::mock_for_test(next_conn);
                core.attach_new_transport(next_transport);
            }
            _ => unreachable!(),
        }
        pump_capture_events(&mut core, &sink_rx, Duration::from_millis(80)).await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        let sent = drain_outbound_ch1_envelopes(&mut out_rx);
        assert!(
            !sent.iter().any(|e| matches!(
                e,
                Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(_))
                    | Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(_))
            )),
            "disconnect path `{mode}` must NEVER emit PCHRequestEvent or PCH InputDeviceEvent to exiting session; got {sent:?}"
        );
        let g = cap_log.lock().unwrap();
        assert!(
            !g.edge_push_armed && !g.active,
            "disconnect path `{mode}` must leave capture disarmed & inactive; armed={} active={} history={:?}",
            g.edge_push_armed,
            g.active,
            g.edge_push_history
        );
        assert!(
            !g.edge_push_history.contains(&true),
            "disconnect path `{mode}` must never transiently re-arm edge push during teardown; history={:?}",
            g.edge_push_history
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pch_state_b_passes_through_90hz_desktop_reflection_without_exiting_pch() {
    let PchTestHarness {
        mut core,
        mut out_rx,
        cap_log,
        sink_rx,
        desktop_ops,
    } = setup_authorized_core_for_pch_test("pch-s09-reflection", false, None, None);
    pump_capture_events(&mut core, &sink_rx, Duration::from_secs(2)).await;

    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(core.is_pch_control_engaged());
    assert!(!core.effective_desktop_paint_cursors());
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    desktop_ops.lock().unwrap().clear();

    core.handle_auth_ch1(AuthCh1Event::XrShellInputButton(
        pico_protocol::messages::XrShellInputButtonEvent {
            sample_time_ms: 100,
            source_type: 99,
            button_id: 0,
            active: true,
        },
    ));
    core.handle_auth_ch1(AuthCh1Event::Motion(pico_protocol::messages::MotionEvent {
        hmd_timestamp_ms: 105,
        display_id: "123456789".to_owned(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_HOVER_ENTER,
        norm_x: 0.4,
        norm_y: 0.5,
        axis_type: 0,
        axis_value: 0,
    }));
    core.handle_auth_ch1(AuthCh1Event::Motion(pico_protocol::messages::MotionEvent {
        hmd_timestamp_ms: 116,
        display_id: "123456789".to_owned(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_HOVER_MOVE,
        norm_x: 0.45,
        norm_y: 0.55,
        axis_type: 0,
        axis_value: 0,
    }));
    core.handle_auth_ch1(AuthCh1Event::InputDevice(InputDeviceEvent::mouse_button(
        pico_protocol::input::MOUSE_BTN_LEFT,
        true,
    )));
    core.handle_auth_ch1(AuthCh1Event::Motion(pico_protocol::messages::MotionEvent {
        hmd_timestamp_ms: 127,
        display_id: "123456789".to_owned(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_MOVE,
        norm_x: 0.5,
        norm_y: 0.6,
        axis_type: 0,
        axis_value: 0,
    }));
    core.handle_auth_ch1(AuthCh1Event::Motion(pico_protocol::messages::MotionEvent {
        hmd_timestamp_ms: 140,
        display_id: "123456789".to_owned(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_HOVER_EXIT,
        norm_x: 0.5,
        norm_y: 0.6,
        axis_type: 0,
        axis_value: 0,
    }));
    core.handle_auth_ch1(AuthCh1Event::XrShellInputButton(
        pico_protocol::messages::XrShellInputButtonEvent {
            sample_time_ms: 141,
            source_type: 99,
            button_id: 0,
            active: false,
        },
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(
        core.is_pch_control_engaged(),
        "entering/moving/clicking/exiting 3D desktop windows MUST NEVER exit PCH State B"
    );
    assert!(cap_log.lock().unwrap().active);
    assert!(!core.is_pch_in_desktop_window());
    assert!(
        drain_outbound_ch1_envelopes(&mut out_rx).is_empty(),
        "0 PCH mode switches or PCHRequestEvent exits allowed while traversing 3D desktop windows"
    );
    let ops = desktop_ops.lock().unwrap();
    assert!(
        ops.contains(&RecordedTestDesktopOp::Button(
            pico_protocol::input::evdev::BTN_LEFT,
            true
        )),
        "reflected left click must reach DesktopInputInjector; ops={ops:?}"
    );
    assert!(
        ops.contains(&RecordedTestDesktopOp::ReleaseAll),
        "HOVER_EXIT / XrShellInputButton(99, false) must release local reflected drag presses; ops={ops:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn set_host_capabilities_bidirectional_vr_readiness_notifies_and_resets_ready_state() {
    use pico_ipc::control::{
        VideoAndMemoryCapabilities, VideoCodecCapability, VideoEncoderBackendKind,
    };

    let PchTestHarness {
        mut core,
        mut out_rx,
        ..
    } = setup_authorized_core_for_pch_test("vr-cap-bidir", false, None, None);
    core.set_host_capabilities(HostCapabilities::default());
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    let vr_caps = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    core.set_host_capabilities(vr_caps);
    let up_sent = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(up_sent.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(ev))
            if ev.result.as_ref().is_some_and(|r| r.result_code == 0)
    )));
    assert!(up_sent.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
            if ev.steamvr_state == 1
    )));

    if let Some(session) = core.authorized_session_mut() {
        session.wireless.steamvr_state = SteamVrState::Ready;
    }
    core.set_host_capabilities(HostCapabilities::default());
    assert_eq!(
        core.authorized_session().unwrap().wireless.steamvr_state,
        SteamVrState::Standby
    );
    let down_sent = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(down_sent.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(ev))
            if ev.result.as_ref().is_some_and(|r| r.result_code == -1)
    )));
    assert!(down_sent.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
            if ev.steamvr_state == 0
    )));
}

#[derive(Debug)]
struct SharedTestAudioBackend {
    captured_tx: Arc<std::sync::Mutex<Option<mpsc::Sender<crate::audio::PcmFrame10ms>>>>,
}

impl crate::audio::AudioIoBackend for SharedTestAudioBackend {
    fn is_available(&self) -> bool {
        true
    }

    fn stop_streams(&mut self) {
        *self.captured_tx.lock().unwrap() = None;
    }

    fn configure_downlink_capture(
        &mut self,
        _mode: crate::audio::DownlinkCaptureMode,
        pcm_tx: Option<mpsc::Sender<crate::audio::PcmFrame10ms>>,
    ) -> Result<(), crate::audio::AudioError> {
        *self.captured_tx.lock().unwrap() = pcm_tx;
        Ok(())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn authorized_session_replacement_auto_cleans_wireless_pch_clipboard_cursor_and_vdisp_state()
{
    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!(
            "pico-session-auto-clean-test-{}",
            std::process::id()
        ))
        .expect("create test tracking shm"),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));
    let captured_tx = Arc::new(std::sync::Mutex::new(None));
    core.audio_bridge = crate::audio::AudioBridge::new(
        Box::new(SharedTestAudioBackend {
            captured_tx: Arc::clone(&captured_tx),
        }),
        Arc::clone(&core.media_gate),
    );
    core.enable_async_clipboard_io();

    let conn_1 = core.allocate_conn_id();
    core.channel_table
        .register_switch_control(1, &[2])
        .expect("register ch1");
    let grant_1 = core.media_gate.grant();
    let mut session_1 = AuthorizedSession::new(
        "HMD-Session-1".to_owned(),
        "192.168.51.21".to_owned(),
        grant_1,
        Arc::clone(&shm_writer),
    );
    session_1.video_streaming_active = true;
    session_1.wireless.active_mode = ActiveStreamingMode::Desktop;
    session_1.wireless.steamvr_state = SteamVrState::Streaming;
    session_1.pch.host_input_capture_active = true;
    session_1.pch.in_desktop_window = true;
    session_1
        .in_flight_vdisp_creates
        .insert("vdisp-a".to_owned());
    session_1
        .in_flight_vdisp_resizes
        .insert("vdisp-b".to_owned());
    let norm_clip = pico_protocol::clipboard::NormalizedClipboard::normalize(
        "text/plain;charset=utf-8",
        "session-1-secret",
        b"session-1-secret",
    )
    .expect("normalize test clipboard");
    session_1
        .pending_remote_clipboard_writes
        .push_back(norm_clip);

    core.replace_connection(ConnectionSlot::Authorized {
        conn_id: conn_1,
        session: session_1,
    });
    assert!(core.is_pch_control_engaged());
    assert!(core.is_pch_in_desktop_window());

    // 替换为 Ch1Idle 后，Session 1 所属无线态、PCH 状态、在途虚拟屏集合与待写远端剪贴板队列必须随枚举销毁自动清空。
    core.replace_connection(ConnectionSlot::Ch1Idle {
        conn_id: conn_1,
        peer_ip: "192.168.51.21".to_owned(),
        pre_verified: None,
    });
    assert!(!core.is_pch_control_engaged());
    assert!(!core.is_pch_in_desktop_window());
    assert!(core.take_pending_remote_clipboard_writes().is_empty());

    let conn_2 = core.allocate_conn_id();
    let grant_2 = core.media_gate.grant();
    let session_2 = AuthorizedSession::new(
        "HMD-Session-2".to_owned(),
        "192.168.51.22".to_owned(),
        grant_2,
        Arc::clone(&shm_writer),
    );
    core.replace_connection(ConnectionSlot::Authorized {
        conn_id: conn_2,
        session: session_2,
    });
    let s2 = core.authorized_session().expect("session 2 active");
    assert_eq!(s2.wireless.active_mode, ActiveStreamingMode::Idle);
    assert_eq!(s2.wireless.steamvr_state, SteamVrState::Standby);
    assert!(s2.in_flight_vdisp_creates.is_empty());
    assert!(s2.in_flight_vdisp_resizes.is_empty());
    assert!(s2.pending_remote_clipboard_writes.is_empty());
    assert!(!core.is_pch_control_engaged());
}

#[tokio::test(flavor = "current_thread")]
async fn direct_downlink_audio_streams_to_media_outbound_without_daemon_core_wakeup() {
    use tokio::io::AsyncReadExt;

    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-direct-audio-test-{}", std::process::id()))
            .expect("create test tracking shm"),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));
    let captured_tx = Arc::new(std::sync::Mutex::new(None));
    core.audio_bridge = crate::audio::AudioBridge::new(
        Box::new(SharedTestAudioBackend {
            captured_tx: Arc::clone(&captured_tx),
        }),
        Arc::clone(&core.media_gate),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (client_res, accept_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
    let mut peer = client_res.unwrap();
    let (server_stream, peer_addr) = accept_res.unwrap();

    let conn_id = core.allocate_conn_id();
    let (in_tx, _in_rx) = mpsc::channel::<TransportInboundEvent>(16);
    let transport = attach_tcp_stream(
        conn_id,
        server_stream,
        peer_addr,
        [0x55; 8],
        false,
        Duration::from_secs(60),
        in_tx,
    );
    core.attach_new_transport(transport);
    core.channel_table
        .register_switch_control(1, &[3])
        .expect("register ch1 and media ch3");

    let grant = core.media_gate.grant();
    let mut session = AuthorizedSession::new(
        "Audio-HMD".to_owned(),
        peer_addr.ip().to_string(),
        grant,
        Arc::clone(&shm_writer),
    );
    session.video_streaming_active = true;
    session.wireless.active_mode = ActiveStreamingMode::Desktop;
    session.wireless.hmd_audio_downlink_channel = Some(3);
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    // 直接从 PipeWire 模拟采集端向 `pcm_tx` 压入一包 10ms 48kHz PCM（1920 B），全程不调用任何 `DaemonCore` 方法！
    let pw_pcm_tx = captured_tx
        .lock()
        .unwrap()
        .clone()
        .expect("AudioBridge direct task must install pcm_tx");
    pw_pcm_tx.try_send([0x3Au8; 1920]).expect("send 10ms PCM");

    let mut rx_buf = BytesMut::new();
    let mut tmp = [0u8; 4096];
    let audio_mux = loop {
        let n = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut tmp))
            .await
            .expect("peer should receive direct audio frame without DaemonCore wakeup")
            .unwrap();
        assert!(n > 0);
        rx_buf.extend_from_slice(&tmp[..n]);
        let mut found = None;
        while let Some(mux) = try_decode_mux_frame(&mut rx_buf).unwrap() {
            if mux.channel == 3 {
                found = Some(mux);
            }
        }
        if let Some(m) = found {
            break m;
        }
    };
    assert_eq!(audio_mux.payload.len(), 1920);
    assert!(audio_mux.payload.iter().all(|&b| b == 0x3A));

    // 会话断开后，捕获发送端被自动清除，旧 `pw_pcm_tx` 不再外发任何帧。
    core.replace_connection(ConnectionSlot::Disconnected);
    assert!(captured_tx.lock().unwrap().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn openxr_registry_pooled_client_token_concurrent_wait_wake_and_end_session_reset() {
    use pico_ipc::render::{
        AcquireSwapchainImageRequest, BeginFrameRequest, CreateSessionRequest,
        CreateSwapchainRequest, EndFrameRequest, EndSessionRequest, FrameSyncDesc,
        ProjectionLayerDesc, ProjectionViewDesc, ReleaseSwapchainImageRequest, RenderHandshakeOk,
        RenderHandshakeRequest, RenderOkEnvelope, RenderRequestEnvelope, SwapchainSubImageRect,
        WaitFrameRequest, WaitSwapchainImageRequest,
    };
    use pico_ipc::version::IpcVersion;
    use tokio::sync::oneshot;

    use crate::openxr_ipc::{FrameConsumeMode, RenderServerEvent, SwapchainAllocMode};

    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-oxr-pool-reg-test-{}", std::process::id()))
            .expect("create test tracking shm"),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));
    core.swapchain_alloc_mode = SwapchainAllocMode::MetadataOnly { slot_count: 1 };
    core.frame_consume_mode = FrameConsumeMode::Deferred;

    // 1) 主连接 (client_id=10) 握手拿 `client_token`，池附加连接 (client_id=11) 携带该 token 共享同一逻辑客户端。
    let (resp10, _) = core.process_render_request(
        10,
        RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: "pool-test".to_owned(),
            attach_client_token: None,
        }),
        Vec::new(),
    );
    let token = match resp10.expect("primary handshake") {
        RenderOkEnvelope::Handshake(RenderHandshakeOk {
            client_token: Some(t),
            ..
        }) => t,
        other => panic!("expected Handshake with client_token, got {other:?}"),
    };

    let (resp11, _) = core.process_render_request(
        11,
        RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: "pool-test".to_owned(),
            attach_client_token: Some(token),
        }),
        Vec::new(),
    );
    assert!(matches!(resp11, Ok(RenderOkEnvelope::Handshake(_))));

    // 2) 在主连接上创建会话与 1 槽 Swapchain，随后在附加连接 11 上直接操作同一 session/swapchain。
    let (cs_resp, _) = core.process_render_request(
        10,
        RenderRequestEnvelope::CreateSession(CreateSessionRequest {
            vulkan_device_uuid: [0u8; 16],
        }),
        Vec::new(),
    );
    let session_id = match cs_resp.unwrap() {
        RenderOkEnvelope::CreateSession(ok) => ok.session_id,
        other => panic!("unexpected {other:?}"),
    };
    let (sc_resp, _) = core.process_render_request(
        11,
        RenderRequestEnvelope::CreateSwapchain(CreateSwapchainRequest {
            session_id,
            width: 64,
            height: 64,
            format: 37,
            array_size: 2,
            sample_count: 1,
            usage_flags: 1,
        }),
        Vec::new(),
    );
    let swapchain_id = match sc_resp.unwrap() {
        RenderOkEnvelope::CreateSwapchain(ok) => ok.swapchain_id,
        other => panic!("unexpected {other:?}"),
    };

    // 第 1 帧使唯一槽位进入 InFlightConsumer，随后再次 Acquire 并在连接 11 上挂起 WaitSwapchainImage。
    let _ = core
        .process_render_request(
            10,
            RenderRequestEnvelope::WaitFrame(WaitFrameRequest { session_id }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            10,
            RenderRequestEnvelope::BeginFrame(BeginFrameRequest { session_id }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            11,
            RenderRequestEnvelope::AcquireSwapchainImage(AcquireSwapchainImageRequest {
                session_id,
                swapchain_id,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            11,
            RenderRequestEnvelope::WaitSwapchainImage(WaitSwapchainImageRequest {
                session_id,
                swapchain_id,
                timeout_ns: i64::MAX,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            11,
            RenderRequestEnvelope::ReleaseSwapchainImage(ReleaseSwapchainImageRequest {
                session_id,
                swapchain_id,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let layer = ProjectionLayerDesc {
        views: vec![ProjectionViewDesc {
            sub_image: SwapchainSubImageRect {
                swapchain_id,
                array_index: 0,
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
            position_xyz: [0.0, 0.0, 0.0],
            fov_radians: [-0.5, 0.5, 0.5, -0.5],
        }],
        render_head_pose: None,
    };
    let _ = core
        .process_render_request(
            10,
            RenderRequestEnvelope::EndFrame(EndFrameRequest {
                session_id,
                display_time: pico_ipc::time::MonotonicNs::from_raw_ns(10_000_000),
                layers: vec![layer.clone()],
                sync: FrameSyncDesc::default(),
            }),
            Vec::new(),
        )
        .0
        .unwrap();

    // 再次 Acquire 槽位 0 并在连接 11 上挂起 WaitSwapchainImage；连接 10 仍可无阻塞并发执行 WaitFrame。
    let _ = core
        .process_render_request(
            11,
            RenderRequestEnvelope::AcquireSwapchainImage(AcquireSwapchainImageRequest {
                session_id,
                swapchain_id,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let (wait_tx1, mut wait_rx1) = oneshot::channel();
    core.handle_render_event(RenderServerEvent::Request {
        client_id: 11,
        request: RenderRequestEnvelope::WaitSwapchainImage(WaitSwapchainImageRequest {
            session_id,
            swapchain_id,
            timeout_ns: i64::MAX,
        }),
        received_fds: Vec::new(),
        reply: wait_tx1,
    });
    assert!(
        wait_rx1.try_recv().is_err(),
        "slot 0 is InFlight so wait must park"
    );

    // 并发连接 10 执行 WaitFrame 立即成功返回！
    let (wf_concurrent, _) = core.process_render_request(
        10,
        RenderRequestEnvelope::WaitFrame(WaitFrameRequest { session_id }),
        Vec::new(),
    );
    assert!(matches!(wf_concurrent, Ok(RenderOkEnvelope::WaitFrame(_))));

    // 下游完成消费归还槽位 -> 挂起的连接 11 立即被唤醒就绪。
    core.openxr_registry
        .complete_consume(session_id, swapchain_id, 0)
        .unwrap();
    let (woken1, _) = wait_rx1.await.expect("wait_rx1 woken");
    assert!(matches!(
        woken1,
        Ok(RenderOkEnvelope::WaitSwapchainImage(ok)) if !ok.timed_out && ok.slot_index == 0
    ));

    // 3) 断开附加连接 11：主连接 10 仍存活，会话绝不被误销毁。
    core.handle_render_event(RenderServerEvent::ClientDisconnected { client_id: 11 });
    assert_eq!(core.openxr_registry.active_session_count(), 1);

    // 4) 调用 `EndSession`：所有未释放/在途 Swapchain 槽位及会话帧状态同步复位，后续新周期立即可用。
    let (es_resp, _) = core.process_render_request(
        10,
        RenderRequestEnvelope::EndSession(EndSessionRequest { session_id }),
        Vec::new(),
    );
    assert!(matches!(es_resp, Ok(RenderOkEnvelope::EndSession(_))));

    // 复位后无需释放旧帧即可重新 WaitFrame -> BeginFrame -> Acquire -> WaitSwapchainImage 立即就绪。
    let _ = core
        .process_render_request(
            10,
            RenderRequestEnvelope::WaitFrame(WaitFrameRequest { session_id }),
            Vec::new(),
        )
        .0
        .unwrap();
    let (bf_after, _) = core.process_render_request(
        10,
        RenderRequestEnvelope::BeginFrame(BeginFrameRequest { session_id }),
        Vec::new(),
    );
    assert!(matches!(
        bf_after,
        Ok(RenderOkEnvelope::BeginFrame(ok)) if !ok.frame_discarded
    ));
    let _ = core
        .process_render_request(
            10,
            RenderRequestEnvelope::AcquireSwapchainImage(AcquireSwapchainImageRequest {
                session_id,
                swapchain_id,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let (wait_after, _) = core.process_render_request(
        10,
        RenderRequestEnvelope::WaitSwapchainImage(WaitSwapchainImageRequest {
            session_id,
            swapchain_id,
            timeout_ns: 0,
        }),
        Vec::new(),
    );
    assert!(matches!(
        wait_after,
        Ok(RenderOkEnvelope::WaitSwapchainImage(ok)) if !ok.timed_out && ok.slot_index == 0
    ));

    // 最后一条连接 10 断开后会话自动清理归零。
    core.handle_render_event(RenderServerEvent::ClientDisconnected { client_id: 10 });
    assert_eq!(core.openxr_registry.active_session_count(), 0);
}

#[test]
fn duplicate_render_handshake_on_same_raw_socket_is_rejected_with_protocol_violation() {
    use pico_ipc::render::{
        CreateSessionRequest, RenderHandshakeRequest, RenderOkEnvelope, RenderRequestEnvelope,
        RenderRpcError,
    };
    use pico_ipc::version::IpcVersion;

    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-oxr-dup-hs-test-{}", std::process::id()))
            .expect("create test tracking shm"),
    );
    let (mut core, _rx) = DaemonCore::new(shm_writer);

    let (hs1, fds1) = core.process_render_request(
        21,
        RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: "dup-handshake-test".to_owned(),
            attach_client_token: None,
        }),
        Vec::new(),
    );
    assert_eq!(fds1.len(), 1);
    let token = match hs1.expect("primary handshake must succeed") {
        RenderOkEnvelope::Handshake(ok) => ok.client_token.expect("token issued"),
        other => panic!("unexpected ok: {other:?}"),
    };

    // 同一主连接 21 再次发送主握手或附加握手均必须拒绝，且不得泄漏新 token / SHM FD 或破坏既有注册
    for dup_token in [None, Some(token)] {
        let (dup_res, dup_fds) = core.process_render_request(
            21,
            RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
                client_version: IpcVersion::CURRENT,
                application_name: "dup-handshake-test".to_owned(),
                attach_client_token: dup_token,
            }),
            Vec::new(),
        );
        assert!(dup_fds.is_empty());
        assert!(matches!(
            dup_res,
            Err(RenderRpcError::ProtocolViolation { .. })
        ));
    }

    // 正常附加的新物理连接 22 成功附加后，若在 22 上再次握手同样被拒绝且不篡改逻辑归属
    let (hs2, fds2) = core.process_render_request(
        22,
        RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: "dup-handshake-test".to_owned(),
            attach_client_token: Some(token),
        }),
        Vec::new(),
    );
    assert!(fds2.is_empty());
    assert!(matches!(hs2, Ok(RenderOkEnvelope::Handshake(_))));
    assert_eq!(core.openxr_registry.resolve_logical_client_id(22), 21);

    let (dup_attached, _) = core.process_render_request(
        22,
        RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: "dup-handshake-test".to_owned(),
            attach_client_token: None,
        }),
        Vec::new(),
    );
    assert!(matches!(
        dup_attached,
        Err(RenderRpcError::ProtocolViolation { .. })
    ));
    assert_eq!(core.openxr_registry.resolve_logical_client_id(22), 21);

    // 原主连接会话创建仍然正常有效
    let (cs, _) = core.process_render_request(
        21,
        RenderRequestEnvelope::CreateSession(CreateSessionRequest {
            vulkan_device_uuid: [3u8; 16],
        }),
        Vec::new(),
    );
    assert!(matches!(cs, Ok(RenderOkEnvelope::CreateSession(_))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vr_worker_full_queue_never_falls_back_to_default_openxr_frame_drainer() {
    use std::os::fd::FromRawFd;
    use std::os::unix::io::OwnedFd;

    use pico_ipc::render::{
        AcquireSwapchainImageRequest, BeginFrameRequest, CreateSessionRequest,
        CreateSwapchainRequest, EndFrameRequest, FrameSyncDesc, ProjectionLayerDesc,
        ProjectionViewDesc, ReleaseSwapchainImageRequest, RenderHandshakeRequest, RenderOkEnvelope,
        RenderRequestEnvelope, SwapchainSubImageRect, WaitFrameRequest, WaitSwapchainImageRequest,
    };
    use pico_ipc::version::IpcVersion;

    use crate::openxr_ipc::{FrameConsumeMode, SubmittedOpenXrFrame, SwapchainAllocMode};
    use crate::udp_probe::UdpProbeStatsUpdate;
    use crate::wireless_stream::{
        CompletedOpenXrConsume, VrStereoWirelessWorker, WirelessStreamTelemetryUpdate,
    };

    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-vr-no-fallback-test-{}", std::process::id()))
            .expect("create test tracking shm"),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));
    let captured_tx = Arc::new(std::sync::Mutex::new(None));
    core.audio_bridge = crate::audio::AudioBridge::new(
        Box::new(SharedTestAudioBackend {
            captured_tx: Arc::clone(&captured_tx),
        }),
        Arc::clone(&core.media_gate),
    );
    core.swapchain_alloc_mode = SwapchainAllocMode::MetadataOnly { slot_count: 1 };
    core.frame_consume_mode = FrameConsumeMode::DeferredAutoDrain;

    // 同时挂载默认排空器 `openxr_frame_tx` 与满队列 `vr_worker`，验证满队列时绝不泄漏到 `openxr_frame_tx`！
    let (default_drain_tx, mut default_drain_rx) = mpsc::channel::<SubmittedOpenXrFrame>(8);
    core.set_openxr_frame_tx(Some(default_drain_tx));
    let (udp_tx, _udp_rx) = mpsc::channel::<UdpProbeStatsUpdate>(4);
    let (tel_tx, _tel_rx) = mpsc::channel::<WirelessStreamTelemetryUpdate>(4);
    let (vr_complete_tx, mut vr_complete_rx) = mpsc::channel::<CompletedOpenXrConsume>(8);
    core.set_wireless_runtime_channels(udp_tx, tel_tx, vr_complete_tx);

    let conn_id = core.allocate_conn_id();
    let grant = core.media_gate.grant();
    let mut session = AuthorizedSession::new(
        "VR-HMD".to_owned(),
        "192.168.51.88".to_owned(),
        grant,
        Arc::clone(&shm_writer),
    );
    session.wireless.active_mode = ActiveStreamingMode::VrStereo;
    session.wireless.vr_worker = Some(VrStereoWirelessWorker::mock_saturated_for_test());
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    let _ = core
        .process_render_request(
            1,
            RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
                client_version: IpcVersion::CURRENT,
                application_name: "vr-full-queue-test".to_owned(),
                attach_client_token: None,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let session_id = match core
        .process_render_request(
            1,
            RenderRequestEnvelope::CreateSession(CreateSessionRequest {
                vulkan_device_uuid: [0u8; 16],
            }),
            Vec::new(),
        )
        .0
        .unwrap()
    {
        RenderOkEnvelope::CreateSession(ok) => ok.session_id,
        other => panic!("unexpected {other:?}"),
    };
    let swapchain_id = match core
        .process_render_request(
            1,
            RenderRequestEnvelope::CreateSwapchain(CreateSwapchainRequest {
                session_id,
                width: 64,
                height: 64,
                format: 37,
                array_size: 2,
                sample_count: 1,
                usage_flags: 1,
            }),
            Vec::new(),
        )
        .0
        .unwrap()
    {
        RenderOkEnvelope::CreateSwapchain(ok) => ok.swapchain_id,
        other => panic!("unexpected {other:?}"),
    };

    let _ = core
        .process_render_request(
            1,
            RenderRequestEnvelope::WaitFrame(WaitFrameRequest { session_id }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            1,
            RenderRequestEnvelope::BeginFrame(BeginFrameRequest { session_id }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            1,
            RenderRequestEnvelope::AcquireSwapchainImage(AcquireSwapchainImageRequest {
                session_id,
                swapchain_id,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            1,
            RenderRequestEnvelope::WaitSwapchainImage(WaitSwapchainImageRequest {
                session_id,
                swapchain_id,
                timeout_ns: 0,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            1,
            RenderRequestEnvelope::ReleaseSwapchainImage(ReleaseSwapchainImageRequest {
                session_id,
                swapchain_id,
            }),
            Vec::new(),
        )
        .0
        .unwrap();

    // 构造未触发的管道读端作为 `sync_fd`，验证满队列丢帧前必须先等 `sync_fd` 可读就绪才归还槽位。
    let mut pipe_fds = [0i32; 2];
    assert_eq!(
        unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) },
        0
    );
    let sync_read_fd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
    let sync_write_fd = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };

    let layer = ProjectionLayerDesc {
        views: vec![ProjectionViewDesc {
            sub_image: SwapchainSubImageRect {
                swapchain_id,
                array_index: 0,
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
            position_xyz: [0.0, 0.0, 0.0],
            fov_radians: [-0.5, 0.5, 0.5, -0.5],
        }],
        render_head_pose: None,
    };
    let (ef_resp, _) = core.process_render_request(
        1,
        RenderRequestEnvelope::EndFrame(EndFrameRequest {
            session_id,
            display_time: pico_ipc::time::MonotonicNs::from_raw_ns(20_000_000),
            layers: vec![layer],
            sync: FrameSyncDesc {
                timeline_semaphore_value: None,
                has_acquire_fence_fd: true,
            },
        }),
        vec![sync_read_fd],
    );
    assert!(matches!(ef_resp, Ok(RenderOkEnvelope::EndFrame(_))));
    assert_eq!(core.vr_worker_rejected_frames(), 1);
    assert!(
        default_drain_rx.try_recv().is_err(),
        "vr_worker full queue MUST NEVER bypass or leak frames to default openxr_frame_tx"
    );

    // `sync_fd` 尚未可读前，槽位不得提前归还！
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        vr_complete_rx.try_recv().is_err(),
        "rejected VR frame must wait for GPU sync_fd before reclaiming swapchain slot"
    );

    // 模拟 GPU 完成写入触发 `sync_fd` 可读 -> 后台回收线程立即通过 `vr_complete_tx` 归还槽位。
    drop(sync_write_fd);
    let reclaimed = tokio::time::timeout(Duration::from_secs(2), vr_complete_rx.recv())
        .await
        .expect("must receive slot reclaim after sync_fd signals")
        .expect("vr_complete_rx closed");
    assert_eq!(reclaimed.session_id, session_id);
    assert_eq!(reclaimed.in_flight_slots, vec![(swapchain_id, 0)]);
    assert!(default_drain_rx.try_recv().is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn vr_hevc10_effective_coded_tracks_and_xrizer_session_recreate_grace_and_stale_transition_guard()
 {
    use pico_ipc::control::{VideoCodecCapability, VrCodecPreference, VrResolutionPreset};
    use pico_ipc::render::{
        CreateSessionOk, CreateSessionRequest, DestroySessionRequest, RenderHandshakeOk,
        RenderHandshakeRequest, RenderOkEnvelope, RenderRequestEnvelope,
    };
    use pico_ipc::version::IpcVersion;
    use pico_protocol::messages::{
        ApplyConnectPermissionRequest, ConnectToExternalDeviceRequest, DeviceInfo,
        PicoConnectState, StartSteamVrStreamingRequest, VideoBitDepthKind,
    };

    let PchTestHarness {
        mut core,
        mut out_rx,
        ..
    } = setup_authorized_core_for_pch_test("vr-official-contract", false, None, None);
    core.host_capabilities
        .video_and_memory
        .supported_codecs
        .push(VideoCodecCapability::Hevc10Bit);
    core.config_store.streaming.game_resolution = VrResolutionPreset::Hd; // 2208 -> effective 1104 -> coded 1152
    core.config_store.streaming.game_codec = VrCodecPreference::Hevc10Bit;
    core.sync_vr_encode_config_from_streaming();
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    // 1) 已授权态收到 ApplyConnectPermissionRequest 返回 state_type == Connected(3)；
    //    同连接重复 ConnectRequest 幂等返回 ConnectResponse(Connected) 绝不静默丢包。
    let conn_id = core.connection.conn_id().expect("authorized conn_id");
    core.handle_pre_auth_ch1(
        conn_id,
        PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd_p4u".to_owned(),
                device_name: "a9210".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "5.12.0".to_owned(),
            }),
            connection_type: ConnectionType::Tcp.as_i32(),
            token: String::new(),
        }),
    );
    let perm_envs = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(perm_envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(r))
            if r.state_type == PicoConnectState::Connected.as_i32()
    )));

    core.handle_pre_auth_ch1(
        conn_id,
        PreAuthCh1Event::ConnectRequest(Box::new(ConnectToExternalDeviceRequest {
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            local_address: "192.168.51.16".to_owned(),
            peer_address: "192.168.51.10".to_owned(),
            is_only_km_reverse_control: false,
            hmd_device_info: None,
            app_info: None,
        })),
    );
    let dup_conn_envs = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(dup_conn_envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(r))
            if r.result.as_ref().is_some_and(|res| res.result_code == 0)
                && r.state_type == PicoConnectState::Connected.as_i32()
    )));

    // 2) OpenXR Handshake 下发当前档位推荐分辨率 2208x2208，CreateSession 进入 Ready(2)
    let (hs_resp, hs_fds) = core.process_render_request(
        77,
        RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: "xrizer-test".to_owned(),
            attach_client_token: None,
        }),
        Vec::new(),
    );
    assert_eq!(hs_fds.len(), 1);
    match hs_resp.expect("handshake ok") {
        RenderOkEnvelope::Handshake(RenderHandshakeOk {
            recommended_eye_width,
            recommended_eye_height,
            ..
        }) => {
            assert_eq!(
                (recommended_eye_width, recommended_eye_height),
                (2208, 2208)
            );
        }
        other => panic!("unexpected handshake response: {other:?}"),
    }

    let (cs1_resp, _) = core.process_render_request(
        77,
        RenderRequestEnvelope::CreateSession(CreateSessionRequest {
            vulkan_device_uuid: [0x11; 16],
        }),
        Vec::new(),
    );
    let sid1 = match cs1_resp.expect("create session 1") {
        RenderOkEnvelope::CreateSession(CreateSessionOk { session_id }) => session_id,
        other => panic!("unexpected: {other:?}"),
    };
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    assert_eq!(
        core.authorized_session().unwrap().wireless.steamvr_state,
        SteamVrState::Ready
    );

    // 2.5) 模拟桌面冷启动 xrizer 在 Ready(2) 握手窗口（头显尚未发回 StartSteamVrStreamingRequest）内
    //      DestroySession(sid1) -> CreateSession(sid1_b)：必须启用宽限期保持 Ready(2)，绝不抖动发 Standby(1)！
    let _ = core.process_render_request(
        77,
        RenderRequestEnvelope::DestroySession(DestroySessionRequest { session_id: sid1 }),
        Vec::new(),
    );
    assert!(
        core.next_openxr_session_exit_deadline().is_some(),
        "Ready(2) state with live OpenXR socket must hold recreate grace"
    );
    assert!(
        drain_outbound_ch1_envelopes(&mut out_rx).is_empty(),
        "must NOT emit premature UpdateSteamVrState(Standby=1) during Ready recreate window"
    );
    assert_eq!(
        core.authorized_session().unwrap().wireless.steamvr_state,
        SteamVrState::Ready
    );
    let (cs1b_resp, _) = core.process_render_request(
        77,
        RenderRequestEnvelope::CreateSession(CreateSessionRequest {
            vulkan_device_uuid: [0x11; 16],
        }),
        Vec::new(),
    );
    let sid1 = match cs1b_resp.expect("create session 1b") {
        RenderOkEnvelope::CreateSession(CreateSessionOk { session_id }) => session_id,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(core.next_openxr_session_exit_deadline().is_none());
    assert!(drain_outbound_ch1_envelopes(&mut out_rx).is_empty());

    // 3) 启动 HEVC 10-bit VR 流：核验 VideoCodecParam.bit_depth == 1、coded == 1152、display(effective) == 1104
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        StartSteamVrStreamingRequest {
            request_id: "start_vr_hevc10".to_owned(),
        },
    ));
    let start_envs = drain_outbound_ch1_envelopes(&mut out_rx);
    let vr_param_req = start_envs
        .iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::SteamVr.as_i32() =>
            {
                Some((**r).clone())
            }
            _ => None,
        })
        .expect("must emit SetStreamingSessionParamRequest(SteamVr)");
    let tracks = &vr_param_req
        .session_param
        .as_ref()
        .expect("session_param")
        .video_tracks;
    assert_eq!(tracks.len(), 2);
    for vt in tracks {
        assert_eq!((vt.src_width, vt.src_height), (2208, 2208));
        assert_eq!((vt.display_width, vt.display_height), (1104, 1104));
        let cp = vt.codec_param.as_ref().expect("codec_param");
        assert_eq!((cp.coded_width, cp.coded_height), (1152, 1152));
        assert_eq!(cp.bit_depth, VideoBitDepthKind::Bit10.as_i32());
    }

    // 4) 模拟 xrizer 在存活连接上 DestroySession(sid1) -> 35ms 后 CreateSession(sid2)：
    //    宽限期内绝不发拆轨 Transition，VR 流无缝保持 ActiveStreamingMode::VrStereo！
    let (ds1_resp, _) = core.process_render_request(
        77,
        RenderRequestEnvelope::DestroySession(DestroySessionRequest { session_id: sid1 }),
        Vec::new(),
    );
    assert!(matches!(ds1_resp, Ok(RenderOkEnvelope::DestroySession(_))));
    assert!(core.next_openxr_session_exit_deadline().is_some());
    assert!(
        drain_outbound_ch1_envelopes(&mut out_rx).is_empty(),
        "DestroySession on live client socket must hold VR stream during recreate grace"
    );
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::VrStereo
    );

    let (cs2_resp, _) = core.process_render_request(
        77,
        RenderRequestEnvelope::CreateSession(CreateSessionRequest {
            vulkan_device_uuid: [0x11; 16],
        }),
        Vec::new(),
    );
    let sid2 = match cs2_resp.expect("create session 2") {
        RenderOkEnvelope::CreateSession(CreateSessionOk { session_id }) => session_id,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(core.next_openxr_session_exit_deadline().is_none());
    assert!(drain_outbound_ch1_envelopes(&mut out_rx).is_empty());
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::VrStereo
    );

    // 5) 模拟连续两次 Transition (T1 -> T2) 后立即重进 VR 时：
    //    无论是更早的 T1 还是 T2 的迟到响应，或前一次同模式 SteamVr 请求的迟到响应，均被 latest_session_param_req_id 精准拦截！
    let _ = core.exit_vr_streaming_to_desktop();
    let stale_tr1_id = drain_outbound_ch1_envelopes(&mut out_rx)
        .into_iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::Transition.as_i32() =>
            {
                Some(r.request_id)
            }
            _ => None,
        })
        .expect("must emit Transition T1");

    // 模拟紧接着又发了一次 StopDisplayStreaming 触发第二条 Transition T2
    core.handle_auth_ch1(AuthCh1Event::StopDisplayStreamingRequest(
        pico_protocol::messages::StopDisplayStreamingRequest {
            request_id: "stop_disp_t2".to_owned(),
            reason_or_flag: 0,
            display_id: String::new(),
        },
    ));
    let stale_tr2_id = drain_outbound_ch1_envelopes(&mut out_rx)
        .into_iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::Transition.as_i32() =>
            {
                Some(r.request_id)
            }
            _ => None,
        })
        .expect("must emit Transition T2");
    assert_ne!(stale_tr1_id, stale_tr2_id);

    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        StartSteamVrStreamingRequest {
            request_id: "restart_vr_2".to_owned(),
        },
    ));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::VrStereo
    );

    // 注入 T1、T2 以及旧 vr_param_req（同模式 SteamVr 旧请求）的迟到响应 -> 全部必须被丢弃！
    for stale_id in [stale_tr1_id, stale_tr2_id] {
        core.handle_auth_ch1(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: stale_id,
                action_type: SessionActionType::Transition.as_i32(),
                session_param: None,
            },
        )));
        assert_eq!(
            core.authorized_session().unwrap().wireless.active_mode,
            ActiveStreamingMode::VrStereo,
            "stale Transition response (including T1 before T2) must NOT kill newly restarted VR stream"
        );
    }
    let mut bogus_old_vr_sp = vr_param_req.session_param.clone().unwrap();
    bogus_old_vr_sp.control_track.as_mut().unwrap().transport =
        Some(pico_protocol::messages::TransportParam {
            connection_type: ConnectionType::Tcp.as_i32(),
            direction: pico_protocol::messages::TrackDirection::Duplex.as_i32(),
            channel_id: 99,
        });
    core.handle_auth_ch1(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
        SetStreamingSessionParamResponse {
            request_id: vr_param_req.request_id.clone(),
            action_type: SessionActionType::SteamVr.as_i32(),
            session_param: Some(bogus_old_vr_sp),
        },
    )));
    assert_ne!(
        core.authorized_session()
            .unwrap()
            .wireless
            .hmd_control_channel,
        Some(99),
        "same-mode stale SteamVr response must NOT overwrite control channel of newer VR session"
    );

    // 6) DestroySession(sid2) 后客户端连接彻底断开 -> 0ms 立即拆轨退出 VR
    let _ = core.process_render_request(
        77,
        RenderRequestEnvelope::DestroySession(DestroySessionRequest { session_id: sid2 }),
        Vec::new(),
    );
    assert!(core.next_openxr_session_exit_deadline().is_some());
    core.handle_render_event(crate::openxr_ipc::RenderServerEvent::ClientDisconnected {
        client_id: 77,
    });
    assert!(core.next_openxr_session_exit_deadline().is_none());
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::Idle
    );
}

#[tokio::test(flavor = "current_thread")]
async fn stage2_inbound_channels_stay_registered_until_matching_session_param_response() {
    // L7：发出 SetStreamingSessionParamRequest(Transition/切流) 后、收到匹配 Response 之前，
    // 旧入站音频/控制通道必须留在 channel_table 放行（零 DropUnregistered），收到 Response 后再解绑旧通道。
    let PchTestHarness {
        mut core,
        mut out_rx,
        ..
    } = setup_authorized_core_for_pch_test("l7-staged-unbind", false, None, None);
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    // 1) 启动 VR 串流并完成协商（绑定音频/控制/反馈入站通道）
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        pico_protocol::messages::StartSteamVrStreamingRequest {
            request_id: "l7_vr_start".to_owned(),
        },
    ));
    let vr_req = drain_outbound_ch1_envelopes(&mut out_rx)
        .into_iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::SteamVr.as_i32() =>
            {
                Some(*r)
            }
            _ => None,
        })
        .expect("must emit SteamVr SetStreamingSessionParamRequest");
    let vr_sp = vr_req.session_param.clone().unwrap();
    let old_ctrl_ch = vr_sp
        .control_track
        .as_ref()
        .and_then(|t| t.transport.as_ref())
        .map(|t| t.channel_id as u8)
        .expect("VR control track channel");
    let old_fb_channels: Vec<u8> = vr_sp
        .video_tracks
        .iter()
        .filter_map(|t| t.transport.as_ref().map(|tp| tp.channel_id as u8))
        .collect();
    assert_eq!(old_fb_channels.len(), 2, "VR stereo must bind 2 video feedback channels");
    core.handle_auth_ch1(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
        SetStreamingSessionParamResponse {
            request_id: vr_req.request_id.clone(),
            action_type: SessionActionType::SteamVr.as_i32(),
            session_param: Some(vr_sp),
        },
    )));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    assert!(matches!(
        core.channel_table.classify(old_ctrl_ch),
        crate::channel_table::ChannelRoute::AuthorizedMedia(_)
    ));
    for &fb_ch in &old_fb_channels {
        assert!(matches!(
            core.channel_table.classify(fb_ch),
            crate::channel_table::ChannelRoute::AuthorizedMedia(_)
        ));
    }

    // 2) 发起退出 VR（发出 Transition Request，头显尚未回复 Response）
    core.exit_vr_streaming_to_desktop().unwrap();
    let tr_req = drain_outbound_ch1_envelopes(&mut out_rx)
        .into_iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::Transition.as_i32() =>
            {
                Some(*r)
            }
            _ => None,
        })
        .expect("must emit Transition SetStreamingSessionParamRequest");

    // 收到 Response 之前，旧 VR 视频反馈通道仍在并集中保持可路由（防止在途包触发 DropUnregistered）
    for &fb_ch in &old_fb_channels {
        assert!(
            matches!(
                core.channel_table.classify(fb_ch),
                crate::channel_table::ChannelRoute::AuthorizedMedia(_)
            ),
            "old VR video feedback channel {fb_ch} must remain registered until Transition Response arrives"
        );
    }

    // 3) 收到匹配的 Transition Response 后，立即提交目标表并卸载旧 VR 视频反馈通道（基础控制通道保留）
    core.handle_auth_ch1(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
        SetStreamingSessionParamResponse {
            request_id: tr_req.request_id,
            action_type: SessionActionType::Transition.as_i32(),
            session_param: None,
        },
    )));
    for &fb_ch in &old_fb_channels {
        assert!(
            matches!(
                core.channel_table.classify(fb_ch),
                crate::channel_table::ChannelRoute::DropUnregistered
            ),
            "old VR video feedback channel {fb_ch} must be unbound once Transition Response is received"
        );
    }
    assert!(matches!(
        core.channel_table.classify(old_ctrl_ch),
        crate::channel_table::ChannelRoute::AuthorizedMedia(_)
    ));
}
