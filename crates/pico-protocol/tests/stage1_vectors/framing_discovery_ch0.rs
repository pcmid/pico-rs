use bytes::BytesMut;
use prost::Message;

use pico_protocol::ProtocolError;
use pico_protocol::ch0::{
    CH0_NOTIFY_PREFIX, CMD_CLOCK_SYNC, CMD_CONNECT_PEER_SERVICE, CMD_KEEP_ALIVE,
    CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PDC, SWITCH_NAME_PICO_CONNECT,
    build_allocate_switch_channel_request, build_allocate_switch_channel_response,
    build_clock_sync_request, build_clock_sync_response, build_connect_peer_service_request,
    build_connect_peer_service_response, build_keep_alive_request, compute_ntp_offset_ns,
    decode_allocate_switch_channel,
};
use pico_protocol::discovery::{
    MDNS_SERVICE_TYPE, ManualIpProbe, MdnsServiceInstance, UDP_DISCOVERY_PORT,
    decode_udp_discovery, encode_udp_discovery, parse_mdns_instance_name,
};
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, CHANNEL_PREAMBLE, MAX_FRAME_PAYLOAD_LEN,
    PRC1_FRAME_LEN, Prc1Preamble, encode_mux_frame, try_decode_mux_frame,
};
use pico_protocol::messages::{
    ClockSyncRequest, ClockSyncResponse, ConnectPeerServiceRequest, ConnectPeerServiceResponse,
    DeviceInfo, KeepAliveMessage, RpcResult, ServiceInfo, ServiceType,
};

#[test]
fn mux_framing_handles_partial_and_coalesced_packets_and_rejects_oversized() {
    let mut wire = BytesMut::new();
    let preamble = Prc1Preamble::new([0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
    wire.extend_from_slice(&preamble.encode_frame());
    encode_mux_frame(CHANNEL_CH0, b"hello", &mut wire).unwrap();
    encode_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, b"world!", &mut wire).unwrap();

    // Feed byte-by-byte / half-packet chunks into decoder buffer
    let mut recv = BytesMut::new();
    let mut decoded = Vec::new();
    for chunk in wire.chunks(3) {
        recv.extend_from_slice(chunk);
        while let Some(frame) = try_decode_mux_frame(&mut recv).unwrap() {
            decoded.push(frame);
        }
    }
    assert!(recv.is_empty());
    assert_eq!(decoded.len(), 3);

    assert_eq!(decoded[0].channel, CHANNEL_PREAMBLE);
    let parsed_prc1 = Prc1Preamble::decode_from_mux(&decoded[0]).unwrap();
    assert_eq!(parsed_prc1, preamble);
    assert_eq!(preamble.encode_frame().len(), PRC1_FRAME_LEN);

    assert_eq!(decoded[1].channel, CHANNEL_CH0);
    assert_eq!(&decoded[1].payload[..], b"hello");

    assert_eq!(decoded[2].channel, CHANNEL_DEFAULT_PICO_CONNECT);
    assert_eq!(&decoded[2].payload[..], b"world!");

    // Reject oversized frame header before allocating 32MiB+
    let mut malicious = BytesMut::new();
    malicious.extend_from_slice(&[0x01]);
    malicious.extend_from_slice(&((MAX_FRAME_PAYLOAD_LEN as u32) + 1).to_be_bytes());
    let err = try_decode_mux_frame(&mut malicious).unwrap_err();
    assert!(matches!(err, ProtocolError::FrameTooLarge { .. }));
}

#[test]
fn discovery_udp_61537_mdns_and_19b_manual_probe_vectors() {
    assert_eq!(UDP_DISCOVERY_PORT, 61537);
    assert_eq!(MDNS_SERVICE_TYPE, "_picoxrss2._tcp.local.");

    // S00 verified 61-byte UDP discovery packet
    let udp_bytes = encode_udp_discovery("xre_6vD2Lu88", 52765).unwrap();
    assert_eq!(udp_bytes.len(), 61);
    let parsed_udp = decode_udp_discovery(&udp_bytes).unwrap();
    assert_eq!(parsed_udp.service_id, "xre_6vD2Lu88");
    assert_eq!(parsed_udp.tcp_port, 52765);

    // DNS-SD instance name (<service_id>._picoxrss2._tcp.local[.]) & SRV port validation without unverified TXT keys
    let full_name = MdnsServiceInstance::new("hmd_vKFJGVOr", 33263)
        .unwrap()
        .full_instance_name();
    assert_eq!(full_name, "hmd_vKFJGVOr._picoxrss2._tcp.local.");
    assert_eq!(
        parse_mdns_instance_name(&full_name).unwrap(),
        "hmd_vKFJGVOr"
    );
    assert_eq!(
        parse_mdns_instance_name("hmd_vKFJGVOr._picoxrss2._tcp.local").unwrap(),
        "hmd_vKFJGVOr"
    );
    let mdns_inst =
        MdnsServiceInstance::from_dns_sd(&full_name, 33263, Some("xre_6vD2Lu88")).unwrap();
    assert_eq!(
        mdns_inst,
        MdnsServiceInstance {
            service_id: "hmd_vKFJGVOr".to_owned(),
            srv_port: 33263,
        }
    );
    assert_eq!(mdns_inst.full_instance_name(), full_name);
    assert!(MdnsServiceInstance::from_dns_sd(&full_name, 0, None).is_err());
    assert!(
        MdnsServiceInstance::from_dns_sd(
            "xre_6vD2Lu88._picoxrss2._tcp.local.",
            33263,
            Some("xre_6vD2Lu88")
        )
        .is_err()
    );
    assert!(parse_mdns_instance_name("._picoxrss2._tcp.local.").is_err());
    assert!(parse_mdns_instance_name("hmd_vKFJGVOr._other._tcp.local.").is_err());

    // S01_r01 f#307 exact 19-byte manual IP probe vector
    let raw_probe: [u8; 19] = [
        0x68, 0x6d, 0x64, 0x5f, 0x76, 0x4b, 0x46, 0x4a, 0x47, 0x56, 0x4f, 0x72, 0x20, 0x33, 0x33,
        0x32, 0x36, 0x33, 0x0a,
    ];
    assert_eq!(&raw_probe, b"hmd_vKFJGVOr 33263\n");
    let probe = ManualIpProbe::decode(&raw_probe, Some("xre_6vD2Lu88")).unwrap();
    assert_eq!(probe.remote_service_id, "hmd_vKFJGVOr");
    assert_eq!(probe.headset_tcp_port, 33263);
    assert_eq!(probe.encode(), raw_probe);

    // Boundary rejections from S00/S01 spec
    assert!(ManualIpProbe::decode(b"", Some("xre_6vD2Lu88")).is_err());
    assert!(ManualIpProbe::decode(b"hmd_vKFJGVOr 0\n", Some("xre_6vD2Lu88")).is_err());
    assert!(ManualIpProbe::decode(b"xre_6vD2Lu88 33263\n", Some("xre_6vD2Lu88")).is_err());
    assert!(ManualIpProbe::decode(b"hmd_vKFJGVOr 33263", Some("xre_6vD2Lu88")).is_err());
}

#[test]
fn ch0_headers_connect_peer_allocate_switch_pdc_and_ntp_clock_sync() {
    // ConnectPeerService (cmd=101)
    let req = ConnectPeerServiceRequest {
        device_info: Some(DeviceInfo {
            device_id: "hmd01".to_owned(),
            device_name: "PICO Space Pro".to_owned(),
            device_os_type: "Android".to_owned(),
            device_version: "6.3.1".to_owned(),
        }),
        service_info: Some(ServiceInfo {
            service_id: "hmd_vKFJGVOr".to_owned(),
            service_name: "PICO".to_owned(),
            service_version: "2.5.6.7".to_owned(),
            service_type: ServiceType::StreamingServiceMrExternal.as_i32(),
        }),
        connection_id: "lEn3BQ".to_owned(),
        session_token: String::new(),
    };
    let pkt = build_connect_peer_service_request(7, &req);
    let raw = pkt.encode().unwrap();
    assert_eq!(raw[0], 0x30);
    let decoded = Ch0Packet::decode(&raw).unwrap();
    match decoded {
        Ch0Packet::Request { cmd, seq, payload } => {
            assert_eq!(cmd, CMD_CONNECT_PEER_SERVICE);
            assert_eq!(seq, 7);
            assert_eq!(ConnectPeerServiceRequest::decode(payload).unwrap(), req);
        }
        other => panic!("unexpected packet: {other:?}"),
    }

    let resp = ConnectPeerServiceResponse {
        result: Some(RpcResult::success()),
        device_info: None,
        service_info: None,
        connection_id: "lEn3BQ".to_owned(),
        session_token: String::new(),
    };
    let resp_raw = build_connect_peer_service_response(7, &resp)
        .encode()
        .unwrap();
    assert_eq!(resp_raw[0], 0x40);
    match Ch0Packet::decode(&resp_raw).unwrap() {
        Ch0Packet::Response {
            seq,
            error_code,
            payload,
        } => {
            assert_eq!(seq, 7);
            assert_eq!(error_code, 0);
            assert_eq!(ConnectPeerServiceResponse::decode(payload).unwrap(), resp);
        }
        other => panic!("unexpected packet: {other:?}"),
    }

    // AllocateSwitchChannelEvent (cmd=201): PICOConnect ch=1 & PDC ch=2
    let alloc_pc = build_allocate_switch_channel_request(11, SWITCH_NAME_PICO_CONNECT, 1);
    let alloc_pdc = build_allocate_switch_channel_request(12, SWITCH_NAME_PDC, 2);
    for (packet, expected_name, expected_ch) in
        [(alloc_pc, "PICOConnect", 1u32), (alloc_pdc, "PDC", 2u32)]
    {
        match Ch0Packet::decode(&packet.encode().unwrap()).unwrap() {
            Ch0Packet::Request { cmd, payload, .. } => {
                assert_eq!(cmd, CMD_PROCESS_SERVICE_REQUEST);
                let parsed = decode_allocate_switch_channel(&payload).unwrap();
                assert_eq!(parsed.service_name, expected_name);
                assert_eq!(parsed.channel_id, expected_ch);
            }
            other => panic!("unexpected packet: {other:?}"),
        }
    }
    let alloc_resp = build_allocate_switch_channel_response(12).encode().unwrap();
    assert_eq!(alloc_resp[0], 0x40);

    // Ch0 Notify 0x2000 | cmd (e.g. 0x20C9 for cmd=201)
    let notify = Ch0Packet::Notify {
        cmd: 201,
        payload: bytes::Bytes::from_static(b"\x08\x01"),
    };
    let notify_bytes = notify.encode().unwrap();
    assert_eq!(&notify_bytes[0..2], &[0x20, 0xC9]);
    assert_eq!(
        u16::from_be_bytes([notify_bytes[0], notify_bytes[1]]),
        CH0_NOTIFY_PREFIX | 201
    );
    assert_eq!(Ch0Packet::decode(&notify_bytes).unwrap(), notify);

    // KeepAlive (3001) & ClockSync (3002) + 4-timestamp NTP formula
    let ka = KeepAliveMessage {
        timestamp_ms: 1_700_000_000_000,
        service_id: "xre_6vD2Lu88".to_owned(),
        connection_id: "lEn3BQ".to_owned(),
        service_version: "2.5.6.7".to_owned(),
    };
    match Ch0Packet::decode(&build_keep_alive_request(1, &ka).encode().unwrap()).unwrap() {
        Ch0Packet::Request { cmd, .. } => assert_eq!(cmd, CMD_KEEP_ALIVE),
        other => panic!("unexpected: {other:?}"),
    }

    let cs_req = ClockSyncRequest {
        seq: 5,
        client_send_us: 1_000_000,
    };
    match Ch0Packet::decode(&build_clock_sync_request(5, &cs_req).encode().unwrap()).unwrap() {
        Ch0Packet::Request { cmd, .. } => assert_eq!(cmd, CMD_CLOCK_SYNC),
        other => panic!("unexpected: {other:?}"),
    }
    let cs_resp = ClockSyncResponse {
        seq: 5,
        client_send_us: 1_000_000, // t1
        server_recv_us: 1_050_500, // t2 (+50,000 offset + 500 one-way)
        server_send_us: 1_050_600, // t3 (+100 server processing)
    };
    let _ = build_clock_sync_response(5, &cs_resp).encode().unwrap();
    let t4_us = 1_001_100; // t4 (+500 return one-way)
    assert_eq!(
        compute_ntp_offset_ns(
            cs_resp.client_send_us,
            cs_resp.server_recv_us,
            cs_resp.server_send_us,
            t4_us
        ),
        50_000_000
    );
    // Extreme u64 values do not panic or wrap around due to i128 intermediate math
    assert_eq!(
        compute_ntp_offset_ns(u64::MAX - 10, u64::MAX, u64::MAX, u64::MAX - 10),
        10_000
    );
}
