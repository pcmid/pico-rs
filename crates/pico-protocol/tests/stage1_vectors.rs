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
use pico_protocol::ch1::{
    AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::clipboard::{
    ClipboardMimeKind, MAX_CLIPBOARD_PAYLOAD_BYTES, NormalizedClipboard, RawClipboardCandidate,
};
use pico_protocol::config::{
    AudioOutputMode, COLOR_MODE_NONE_LINKED_UI_GAMMA, ChromaHistoryColor, ColorMode,
    FaceTrackingPreset, HostConnectPolicy, OpenXrRuntimeChoice, PeerConfigPatch, StreamingSettings,
    VerificationMode, VirtualDisplayDesc, VstChromaKey, controller_sensitivity_ui_to_wire,
    encode_full_wire_config, encode_full_wire_config_for_mode, gamma_ui_to_wire,
    parse_peer_config_json, sharpen_ui_pct_to_wire,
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
    AddVirtualDisplayRequest, ApplyConnectPermissionRequest, ClockSyncRequest, ClockSyncResponse,
    ConnectPeerServiceRequest, ConnectPeerServiceResponse, ConnectToExternalDeviceResponse,
    ConnectionType, DeviceInfo, InputDeviceEvent, InputDeviceType, KeepAliveMessage,
    OperateGameEnvCheckEvent, PchActiveEvent, PicoConnectAppInfo, PicoConnectState, Point2D,
    RESULT_CODE_INIT_CONNECT_PERMISSION, RESULT_CODE_INVALID_PEER_CONNECT_STATE,
    ResetConnectPermissionEvent, RpcResult, ServiceInfo, ServiceType,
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

#[test]
fn stage1_wire_hex_vectors_for_clipboard_pch_input_and_ch1_classification() {
    // S05_S06 f#3387 exact wire bytes:
    // 01 00000030 12 14 "ClipboardUpdateEvent" 1a 18 12 0a "text/plain" 1a 0a "init_reset"
    let clip_init = NormalizedClipboard::normalize("text/plain", "init_reset", b"").unwrap();
    let frame_3387 = encode_ch1_mux_frame(
        CHANNEL_DEFAULT_PICO_CONNECT,
        &Ch1EventEnvelope::Auth(AuthCh1Event::ClipboardUpdate(
            clip_init.to_wire_event().unwrap(),
        )),
    )
    .unwrap();
    let mut expected_3387 = vec![0x01, 0x00, 0x00, 0x00, 0x30, 0x12, 0x14];
    expected_3387.extend_from_slice(b"ClipboardUpdateEvent");
    expected_3387.extend_from_slice(&[0x1a, 0x18, 0x12, 0x0a]);
    expected_3387.extend_from_slice(b"text/plain");
    expected_3387.extend_from_slice(&[0x1a, 0x0a]);
    expected_3387.extend_from_slice(b"init_reset");
    assert_eq!(&frame_3387[..], expected_3387.as_slice());

    // S05_S06 f#3547 exact wire bytes:
    // 01 0000003d 12 14 "ClipboardUpdateEvent" 1a 25 12 0a "text/plain" 1a 17 "pico_clip_test_20261213"
    let clip_test =
        NormalizedClipboard::normalize("text/plain", "pico_clip_test_20261213", b"").unwrap();
    let frame_3547 = encode_ch1_mux_frame(
        CHANNEL_DEFAULT_PICO_CONNECT,
        &Ch1EventEnvelope::Auth(AuthCh1Event::ClipboardUpdate(
            clip_test.to_wire_event().unwrap(),
        )),
    )
    .unwrap();
    assert_eq!(&frame_3547[0..5], &[0x01, 0x00, 0x00, 0x00, 0x3d]);

    // 4-MIME normalization, priority & anti-loopback equality:
    // image/jpeg 未转码绝不冒充 image/png，真实 PNG（含标准 8 字节 PNG 签名）优先于 HTML/RTF/文本
    let valid_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00];
    let jpeg_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    let candidates = vec![
        RawClipboardCandidate {
            raw_mime: "text/plain;charset=utf-8".to_owned(),
            plain_text: "hello".to_owned(),
            payload_bytes: b"hello".to_vec(),
        },
        RawClipboardCandidate {
            raw_mime: "text/rtf".to_owned(),
            plain_text: "hello".to_owned(),
            payload_bytes: b"{\\rtf1 hello}".to_vec(),
        },
        RawClipboardCandidate {
            raw_mime: "text/html".to_owned(),
            plain_text: "hello".to_owned(),
            payload_bytes: b"<b>hello</b>".to_vec(),
        },
        RawClipboardCandidate {
            raw_mime: "image/png".to_owned(),
            plain_text: "ignored".to_owned(),
            payload_bytes: valid_png.clone(),
        },
        RawClipboardCandidate {
            raw_mime: "image/jpeg".to_owned(),
            plain_text: "ignored".to_owned(),
            payload_bytes: jpeg_bytes.clone(),
        },
    ];
    let best = NormalizedClipboard::select_preferred(&candidates)
        .unwrap()
        .unwrap();
    assert_eq!(best.kind, ClipboardMimeKind::ImagePng);
    assert_eq!(best.plain_text, "");
    assert_eq!(best.data, valid_png);

    // 纯 image/jpeg 候选绝不伪造 image/png 头：单独出现返回 Ok(None)，与文本共存时降级选文本
    assert_eq!(
        NormalizedClipboard::select_preferred(&[RawClipboardCandidate {
            raw_mime: "image/jpeg".to_owned(),
            plain_text: String::new(),
            payload_bytes: jpeg_bytes.clone(),
        }])
        .unwrap(),
        None
    );
    assert!(matches!(
        NormalizedClipboard::normalize("image/jpeg", "", &jpeg_bytes),
        Err(ProtocolError::InvalidClipboardPayload(_))
    ));
    assert!(matches!(
        NormalizedClipboard::normalize("image/png", "", &jpeg_bytes),
        Err(ProtocolError::InvalidClipboardPayload(_))
    ));
    // 入站 HMD -> PC 的合法 image/jpeg 必须正常接受，损坏魔数则拒收
    let inbound_jpeg =
        NormalizedClipboard::from_wire_event(&pico_protocol::messages::ClipboardUpdateEvent {
            index: 0,
            mime_type: "image/jpeg".to_owned(),
            text: String::new(),
            data: jpeg_bytes.clone(),
        })
        .unwrap();
    assert_eq!(inbound_jpeg.kind, ClipboardMimeKind::ImageJpeg);
    assert_eq!(inbound_jpeg.data, jpeg_bytes);
    assert!(matches!(
        NormalizedClipboard::from_wire_event(&pico_protocol::messages::ClipboardUpdateEvent {
            index: 0,
            mime_type: "image/jpeg".to_owned(),
            text: String::new(),
            data: vec![0x00, 0x01, 0x02, 0x03],
        }),
        Err(ProtocolError::InvalidClipboardPayload(_))
    ));

    let rtf_norm = NormalizedClipboard::normalize("text/rtf", "plain", b"{\\rtf1 plain}").unwrap();
    assert_eq!(rtf_norm.kind, ClipboardMimeKind::ApplicationRtf);
    let rtf_norm_2 =
        NormalizedClipboard::normalize("application/rtf", "plain", b"{\\rtf1 plain}").unwrap();
    assert!(rtf_norm.content_eq(&rtf_norm_2));
    assert_eq!(rtf_norm.fingerprint(), rtf_norm_2.fingerprint());

    let mut oversized = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    oversized.resize(MAX_CLIPBOARD_PAYLOAD_BYTES, b'a');
    assert!(matches!(
        NormalizedClipboard::normalize("image/png", "", &oversized),
        Err(ProtocolError::ClipboardTooLarge { .. })
    ));

    // PCHActiveEvent exact wire bytes: false -> 0 bytes, true -> [0x08, 0x01]
    assert!(
        PchActiveEvent {
            active: false,
            show_cursor: false
        }
        .encode_to_vec()
        .is_empty()
    );
    assert_eq!(
        PchActiveEvent {
            active: true,
            show_cursor: false
        }
        .encode_to_vec(),
        vec![0x08, 0x01]
    );

    // InputDeviceEvent exact wire lengths: reset 4B (22 00 2a 00), wheel 13B, click 18B / 16B
    assert_eq!(
        InputDeviceEvent::keyboard_reset().encode_to_vec(),
        vec![0x22, 0x00, 0x2a, 0x00]
    );
    assert_eq!(
        InputDeviceEvent::mouse_scroll(0.0, -100.0)
            .encode_to_vec()
            .len(),
        13
    );
    assert_eq!(
        InputDeviceEvent::mouse_scroll(0.0, 200.0)
            .encode_to_vec()
            .len(),
        13
    );
    assert_eq!(
        InputDeviceEvent {
            device_type: InputDeviceType::Mouse.as_i32(),
            keycode: 0,
            down: true,
            relative: Some(Point2D { x: 0.0, y: 0.0 }),
            absolute: Some(Point2D { x: 512.0, y: 384.0 }),
        }
        .encode_to_vec()
        .len(),
        18
    );
    assert_eq!(
        InputDeviceEvent {
            device_type: InputDeviceType::Mouse.as_i32(),
            keycode: 0,
            down: false,
            relative: Some(Point2D { x: 0.0, y: 0.0 }),
            absolute: Some(Point2D { x: 512.0, y: 384.0 }),
        }
        .encode_to_vec()
        .len(),
        16
    );

    // PreAuthCh1Event vs AuthCh1Event classification
    let pre_auth_env = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ResetConnectPermission(
        ResetConnectPermissionEvent {
            reason: Some(RpcResult::new(
                RESULT_CODE_INIT_CONNECT_PERMISSION,
                "Init Connect Permission",
            )),
            state_type: PicoConnectState::Idle.as_i32(),
        },
    ));
    let pre_bytes = pico_protocol::ch1::encode_ch1_event(&pre_auth_env);
    assert!(matches!(
        decode_ch1_event(&pre_bytes).unwrap(),
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ResetConnectPermission(_))
    ));

    let apply_env = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionRequest(
        ApplyConnectPermissionRequest {
            device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            token: "1234567890123456".to_owned(),
        },
    ));
    assert!(matches!(
        decode_ch1_event(&pico_protocol::ch1::encode_ch1_event(&apply_env)).unwrap(),
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionRequest(_))
    ));

    let pending_dup = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(Box::new(
        ConnectToExternalDeviceResponse {
            result: Some(RpcResult::new(
                RESULT_CODE_INVALID_PEER_CONNECT_STATE,
                "Invalid Peer PICO Connect State",
            )),
            hmd_device_info: None,
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            state_type: PicoConnectState::Connecting.as_i32(),
            config_json_str: String::new(),
        },
    )));
    assert!(matches!(
        decode_ch1_event(&pico_protocol::ch1::encode_ch1_event(&pending_dup)).unwrap(),
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(_))
    ));

    let auth_vdisp = Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayRequest(
        AddVirtualDisplayRequest {
            request_id: "4da9yAdL".to_owned(),
            frame_rate: 90,
        },
    ));
    assert!(matches!(
        decode_ch1_event(&pico_protocol::ch1::encode_ch1_event(&auth_vdisp)).unwrap(),
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayRequest(_))
    ));

    // OperateGameEnvCheckEvent (tag 101) Ch1 round-trip
    let auth_env_check = Ch1EventEnvelope::Auth(AuthCh1Event::OperateGameEnvCheck(
        OperateGameEnvCheckEvent { operation: 1 },
    ));
    let decoded_env_check =
        decode_ch1_event(&pico_protocol::ch1::encode_ch1_event(&auth_env_check)).unwrap();
    assert_eq!(decoded_env_check, auth_env_check);

    // PicoConnectAppInfo high field tags (1001..3003) round-trip
    let app_info = PicoConnectAppInfo {
        app_version_code: 10,
        app_version_name: "20.6.7".to_owned(),
        platform_type: "linux".to_owned(),
        platform_version_name: "6.12".to_owned(),
        cpu_model: "x86_64".to_owned(),
        memory_size: "32GB".to_owned(),
        graphics_card: "Vulkan GPU".to_owned(),
    };
    assert_eq!(
        PicoConnectAppInfo::decode(app_info.encode_to_vec().as_slice()).unwrap(),
        app_info
    );
}

#[test]
fn streaming_settings_19_groups_chroma_key_and_lossless_alpha_projection() {
    // Parameter math vectors from STAGE1_PROTOCOL_SPEC.md Section 3
    assert_eq!(sharpen_ui_pct_to_wire(41).unwrap(), 0.41);
    assert_eq!(sharpen_ui_pct_to_wire(95).unwrap(), 0.95);
    assert_eq!(sharpen_ui_pct_to_wire(100).unwrap(), 0.95);
    assert_eq!(gamma_ui_to_wire(1.16, false).unwrap(), 1.044);
    assert_eq!(controller_sensitivity_ui_to_wire(74).unwrap(), 37);
    assert_eq!(controller_sensitivity_ui_to_wire(50).unwrap(), 25);
    assert_eq!(FaceTrackingPreset::VrcftCompat.to_wire_pair(), (1, 2));
    assert_eq!(FaceTrackingPreset::HybridFtLipsync.to_wire_pair(), (4, 0));

    // 10-field VstChromaKey validation & rejection of 11th field `edgeSmoothing`
    let valid_chroma = VstChromaKey {
        enabled: true,
        algorithm: 3,
        key_color: [0.1, 0.8, 0.2],
        similarity: 0.45,
        smoothness: 0.12,
        spill: 0.25,
        saturation_guard: 0.3,
        sv_weight: 0.5,
        transparency: 0.9,
        history_colors: vec![ChromaHistoryColor {
            key_color: [0.0, 1.0, 0.0],
            transparency: 1.0,
        }],
    };
    valid_chroma.validate().unwrap();
    let chroma_val = serde_json::to_value(&valid_chroma).unwrap();
    assert_eq!(chroma_val.as_object().unwrap().len(), 10);
    assert!(chroma_val.get("edgeSmoothing").is_none());

    let mut invalid_chroma = valid_chroma.clone();
    invalid_chroma.similarity = 0.61; // max is 0.6
    assert!(invalid_chroma.validate().is_err());

    let with_edge_smoothing = r#"{
        "game": {
            "vstChromaKey": {
                "enabled": true,
                "algorithm": 3,
                "keyColor": [0.0, 1.0, 0.0],
                "similarity": 0.3,
                "smoothness": 0.1,
                "spill": 0.1,
                "saturationGuard": 0.2,
                "svWeight": 0.5,
                "transparency": 1.0,
                "historyColors": [],
                "edgeSmoothing": true
            }
        }
    }"#;
    assert!(parse_peer_config_json(with_edge_smoothing).is_err());

    // Lossless developer_mode vs alpha_enabled separation & encode_full_wire_config projection
    let mut settings = StreamingSettings {
        developer_mode: false,
        alpha_enabled: true,
        depth_enabled: true,
        vst_chroma_key: Some(valid_chroma),
        ..StreamingSettings::default()
    };
    let policy = HostConnectPolicy::default();
    let vdisps = vec![VirtualDisplayDesc {
        display_id: "371097774".to_owned(),
        width: 2560,
        height: 1440,
        frame_rate: 90,
        position_x: 1280,
        position_y: 0,
        rotation: 0,
    }];

    let wire_json_off = encode_full_wire_config(&settings, &policy, &vdisps).unwrap();
    let parsed_off: serde_json::Value = serde_json::from_str(&wire_json_off).unwrap();
    // alpha_enabled stays true in StreamingSettings, while wire alpha_extension projects to false!
    assert!(settings.alpha_enabled);
    assert!(!settings.developer_mode);
    assert_eq!(parsed_off["game"]["developerMode"], false);
    assert_eq!(parsed_off["game"]["alpha_extension"], false);
    assert_eq!(parsed_off["game"]["depth_extension"], false);
    assert!(
        parsed_off["game"].get("runtime").is_none(),
        "full wire config_json_string must omit game.runtime to match S09/S10/S10b pcaps"
    );
    assert_eq!(parsed_off["audio"]["bypass"], false);
    assert_eq!(
        parsed_off["game"]["bodyTracker"].as_array().unwrap().len(),
        14
    );
    assert_eq!(parsed_off["virtualDisplays"].as_array().unwrap().len(), 1);

    // Turning developer_mode on immediately exposes the preserved alpha_enabled = true
    settings.developer_mode = true;
    let wire_json_on = encode_full_wire_config(&settings, &policy, &vdisps).unwrap();
    let parsed_on: serde_json::Value = serde_json::from_str(&wire_json_on).unwrap();
    assert_eq!(parsed_on["game"]["developerMode"], true);
    assert_eq!(parsed_on["game"]["alpha_extension"], true);
    assert_eq!(parsed_on["game"]["depth_extension"], true);

    // ColorMode::None incremental wire JSON links gamma = 1.11 * 0.9 = 0.999 (wireless) or 1.11 (DP-VR)
    let none_json = PeerConfigPatch::GameColorMode(ColorMode::None)
        .encode_incremental_wire_json()
        .unwrap();
    let none_val: serde_json::Value = serde_json::from_str(&none_json).unwrap();
    assert_eq!(none_val["game"]["colorMode"], "none");
    assert_eq!(none_val["game"]["gamma"], 0.999);

    let none_dp_json = PeerConfigPatch::GameColorMode(ColorMode::None)
        .encode_incremental_wire_json_for_mode(true)
        .unwrap();
    let none_dp_val: serde_json::Value = serde_json::from_str(&none_dp_json).unwrap();
    assert_eq!(none_dp_val["game"]["colorMode"], "none");
    assert_eq!(
        none_dp_val["game"]["gamma"],
        COLOR_MODE_NONE_LINKED_UI_GAMMA
    );

    let gamma_dp_json = PeerConfigPatch::GameGammaUi(1.16)
        .encode_incremental_wire_json_for_mode(true)
        .unwrap();
    let gamma_dp_val: serde_json::Value = serde_json::from_str(&gamma_dp_json).unwrap();
    assert_eq!(gamma_dp_val["game"]["gamma"], 1.16);

    // Full wire config DP-VR mode directly projects gamma without round-trip JSON patching
    settings.game_gamma_ui = 1.16;
    assert_eq!(
        encode_full_wire_config(&settings, &policy, &vdisps).unwrap(),
        encode_full_wire_config_for_mode(&settings, &policy, &vdisps, false).unwrap()
    );
    let dp_full: serde_json::Value = serde_json::from_str(
        &encode_full_wire_config_for_mode(&settings, &policy, &vdisps, true).unwrap(),
    )
    .unwrap();
    assert_eq!(dp_full["game"]["gamma"], 1.16);

    // diff_patches omits redundant GameGammaUi when switching GameColorMode -> ColorMode::None
    let base = StreamingSettings::default();
    let mut switched_none = base.clone();
    switched_none.game_color_mode = ColorMode::None;
    switched_none.game_gamma_ui = COLOR_MODE_NONE_LINKED_UI_GAMMA;
    assert_eq!(
        base.diff_patches(&switched_none),
        vec![PeerConfigPatch::GameColorMode(ColorMode::None)]
    );

    let mut changed_gamma = base.clone();
    changed_gamma.game_gamma_ui = 1.16;
    assert_eq!(
        base.diff_patches(&changed_gamma),
        vec![PeerConfigPatch::GameGammaUi(1.16)]
    );
}

#[test]
fn peer_json_connect_injection_has_zero_side_effects_on_host_policy() {
    let original_policy = HostConnectPolicy {
        verification_mode: VerificationMode::SameAccount,
        account_user_id: Some("host_owner_uid".to_owned()),
        confirm_wireless_connect: true,
        auto_connect: false,
        auto_km_reverse_control: false,
    };
    let policy_snapshot = original_policy.clone();
    let mut streaming = StreamingSettings::default();

    let malicious_peer_json = r#"{
        "connect": {
            "verificationMode": "Guest",
            "verification": false,
            "token": "attacker_uid",
            "accountUserId": "attacker_uid",
            "confirmWirelessConnect": false,
            "autoConnect": true,
            "autoKmReverseControl": true
        },
        "desktop": {
            "sharpenRate": 0.41,
            "mipmapBias": -0.05,
            "clipboard": true
        },
        "game": {
            "performancePanel": true,
            "asw": true,
            "sharpenRate": 0.3,
            "superResolution": true,
            "colorMode": "rec2020",
            "gamma": 1.044,
            "developerMode": false,
            "alpha_extension": true,
            "depth_extension": false,
            "handTracking": true,
            "controllerSensitivity": 37,
            "faceTrackingMode": 1,
            "faceTrackingTransferProtocol": 2,
            "runtime": "openxr",
            "autoBitrate": false
        },
        "audio": {
            "desktopSpatialAudioEnabled": false,
            "mic": false,
            "output": "hmd"
        }
    }"#;

    let (patches, ignored) = parse_peer_config_json(malicious_peer_json).unwrap();

    // Every single injected connect.* field must be captured in IgnoredConnectFields
    for field in [
        "connect.verificationMode",
        "connect.verification",
        "connect.token",
        "connect.accountUserId",
        "connect.confirmWirelessConnect",
        "connect.autoConnect",
        "connect.autoKmReverseControl",
    ] {
        assert!(
            ignored.contains(field),
            "expected {field} to be recorded in IgnoredConnectFields, got {:?}",
            ignored.fields
        );
    }

    // Apply patches to StreamingSettings (HostConnectPolicy is physically unreachable)
    streaming.apply_peer_patches(&patches);
    assert_eq!(original_policy, policy_snapshot);

    // Valid streaming patches took effect cleanly
    assert_eq!(streaming.desktop_sharpen_pct, 41);
    assert_eq!(streaming.desktop_mipmap_bias, -0.05);
    assert!(streaming.desktop_clipboard);
    assert!(streaming.game_performance_panel);
    assert!(streaming.game_asw);
    assert_eq!(streaming.game_sharpen_pct, 30);
    assert!(streaming.game_super_resolution);
    assert_eq!(streaming.game_color_mode, ColorMode::Rec2020);
    assert_eq!(streaming.game_gamma_ui, 1.16);
    assert!(!streaming.developer_mode);
    assert!(streaming.alpha_enabled);
    assert!(!streaming.depth_enabled);
    assert!(streaming.game_hand_tracking);
    assert_eq!(streaming.game_controller_sensitivity_pct, 74);
    assert_eq!(
        streaming.game_face_tracking,
        FaceTrackingPreset::VrcftCompat
    );
    assert!(patches.contains(&PeerConfigPatch::GameRuntime(OpenXrRuntimeChoice::OpenXr)));
    assert_eq!(
        PeerConfigPatch::GameRuntime(OpenXrRuntimeChoice::SteamXr)
            .encode_incremental_wire_json()
            .unwrap(),
        r#"{"game":{"runtime":"steamxr"}}"#
    );
    assert!(!streaming.game_auto_bitrate);
    assert!(!streaming.audio_desktop_spatial_enabled);
    assert!(!streaming.audio_mic_enabled);
    assert_eq!(streaming.audio_output, AudioOutputMode::Hmd);

    // Legacy agent_config.json containing removed "game_runtime" deserializes cleanly and drops it on save
    let mut legacy_val = serde_json::to_value(&streaming).unwrap();
    legacy_val
        .as_object_mut()
        .unwrap()
        .insert("game_runtime".to_owned(), serde_json::json!("openxr"));
    let from_legacy: StreamingSettings = serde_json::from_value(legacy_val).unwrap();
    assert_eq!(from_legacy, streaming);
    assert!(
        !serde_json::to_string(&from_legacy)
            .unwrap()
            .contains("game_runtime")
    );
}
