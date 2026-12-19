use std::sync::Arc;

use bytes::BytesMut;
use pico_ipc::control::{StreamingTelemetryView, VirtualDisplayDesc};
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, encode_ch1_mux_frame};
use pico_protocol::frame::{MuxFrame, try_decode_mux_frame};
use pico_protocol::messages::{
    ConnectionType, DesktopStreamingHmdEvent, DisconnectFromPeerDeviceRequest,
};
use tokio::net::{TcpListener, TcpStream};

use super::super::*;
use super::harness::make_test_physical_display;
use crate::connection_slot::{AuthorizedSession, ConnectionSlot};
use crate::protocol_session::{TransportInboundEvent, attach_tcp_stream};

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
