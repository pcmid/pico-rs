use prost::Message;

use pico_protocol::ProtocolError;
use pico_protocol::ch1::{
    AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::clipboard::{
    ClipboardMimeKind, MAX_CLIPBOARD_PAYLOAD_BYTES, NormalizedClipboard, RawClipboardCandidate,
};
use pico_protocol::frame::CHANNEL_DEFAULT_PICO_CONNECT;
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ApplyConnectPermissionRequest, ConnectToExternalDeviceResponse,
    ConnectionType, InputDeviceEvent, InputDeviceType, OperateGameEnvCheckEvent, PchActiveEvent,
    PicoConnectAppInfo, PicoConnectState, Point2D, RESULT_CODE_INIT_CONNECT_PERMISSION,
    RESULT_CODE_INVALID_PEER_CONNECT_STATE, ResetConnectPermissionEvent, RpcResult,
};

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
        InputDeviceEvent::mouse_scroll(0.0, -20.0)
            .encode_to_vec()
            .len(),
        13
    );
    assert_eq!(
        InputDeviceEvent::mouse_scroll(0.0, 40.0)
            .encode_to_vec()
            .len(),
        13
    );
    assert_eq!(
        InputDeviceEvent {
            device_type: InputDeviceType::Mouse.as_i32(),
            keycode: 0,
            down: true,
            relative: Some(Point2D {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            }),
            absolute: Some(Point2D {
                x: 512.0,
                y: 384.0,
                z: 0.0,
            }),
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
            relative: Some(Point2D {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            }),
            absolute: Some(Point2D {
                x: 512.0,
                y: 384.0,
                z: 0.0,
            }),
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
