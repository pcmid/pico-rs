use std::net::Ipv4Addr;
use std::os::unix::io::AsFd;

use bytes::{BufMut, BytesMut};
use pico_ipc::IpcError;
use pico_ipc::control::{
    ConnectionStateView, ControlClientMessage, ControlCommand, ControlHandshake,
    ControlHandshakeAck, ControlServerMessage, DaemonStateView, DesktopPortalCapabilities,
    DiagnosticFrame, DiagnosticLogEntry, DiagnosticLogLevel, DirectDisplayCapabilities,
    HostCapabilities, MAX_IPC_FRAME_LEN, OpenXrRuntimeActivationView, PendingConfirmView,
    StreamingSettings, TrackingTelemetryView, VideoAndMemoryCapabilities, VideoCodecCapability,
    VideoEncoderBackendKind, encode_control_frame, parse_manual_peer_endpoint,
    sharpen_ui_pct_to_wire, try_decode_control_frame,
};
use pico_ipc::time::WallUnixMs;
use pico_ipc::version::IpcVersion;

#[test]
fn host_capabilities_and_daemon_state_view_roundtrip_and_defaults() {
    let default_caps = HostCapabilities::default();
    assert!(
        default_caps
            .video_and_memory
            .available_encoder_backends
            .is_empty()
    );
    assert!(default_caps.video_and_memory.supported_codecs.is_empty());
    assert!(!default_caps.video_and_memory.vulkan_external_memory_dma_buf);
    assert!(!default_caps.desktop_portal.screencast_monitor_source);
    assert!(!default_caps.direct_display.wayland_drm_lease_available);
    assert_eq!(default_caps.direct_display.leasable_connector_count, 0);

    let probed_caps = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![
                VideoCodecCapability::H264,
                VideoCodecCapability::Hevc,
                VideoCodecCapability::Hevc10Bit,
            ],
            vulkan_external_memory_dma_buf: true,
            vulkan_external_memory_opaque_fd: true,
            vulkan_external_semaphore_fd: true,
        },
        desktop_portal: DesktopPortalCapabilities {
            screencast_monitor_source: true,
            screencast_window_source: true,
            screencast_virtual_source: false,
            screencast_multi_stream: false,
            remote_desktop_control: false,
            evdev_input_capture: true,
            pipewire_audio: true,
            wayland_clipboard: true,
            wayland_image_copy_capture: true,
            wayland_wlr_screencopy: true,
            wayland_virtual_pointer: true,
            wayland_virtual_keyboard: true,
            uinput_writable: true,
            compositor_virtual_output_ipc: false,
        },
        direct_display: DirectDisplayCapabilities {
            wayland_drm_lease_available: true,
            leasable_connector_count: 1,
        },
    };

    let view = DaemonStateView {
        revision: 9,
        manual_detect_endpoint: Some("192.168.50.16:52766".to_owned()),
        connection_state: ConnectionStateView::AwaitingWirelessConfirm(PendingConfirmView {
            request_token: 3,
            hmd_name: "PICO Space Pro".to_owned(),
            peer_ip: "192.168.51.16".to_owned(),
            remaining_ms: 24_500,
        }),
        disconnect_enabled: true,
        streaming_settings: StreamingSettings {
            developer_mode: false,
            alpha_enabled: true,
            ..StreamingSettings::default()
        },
        openxr_active_sessions: 2,
        host_capabilities: probed_caps,
        openxr_runtime: OpenXrRuntimeActivationView {
            is_pico_active: true,
            is_steamvr_active: false,
            preferred_runtime: Some(pico_ipc::control::OpenXrRuntimeChoice::OpenXr),
            active_manifest_path: Some(
                "/home/user/.config/openxr/1/active_runtime.json".to_owned(),
            ),
            can_rollback: true,
            last_error: None,
            xrizer_detected_path: Some("/opt/xrizer".to_owned()),
            is_xrizer_active: true,
            openvr_active_runtime_path: Some("/opt/xrizer".to_owned()),
            has_pending_openvr_restore: true,
        },
        tracking_telemetry: TrackingTelemetryView {
            session_generation: 7,
            hmd_online: true,
            hmd_position: [0.1, 1.65, -0.25],
            hmd_orientation: [0.0, 0.0, 0.0, 1.0],
            left_controller_online: true,
            right_controller_online: false,
            tracking_hz: 90.0,
            published_pose_count: 12_345,
            rtt_us: 1_850,
            ntp_offset_ns: 142_962_580_948_500,
            aligned_offset_ns: 142_962_580_920_000,
            residual_offset_ns: 28_500,
            clock_synced: true,
            clock_drift_ns: -15_000,
            hand_tracking_active: true,
            eye_tracking_active: false,
            face_tracking_active: true,
        },
        streaming_telemetry: pico_ipc::control::StreamingTelemetryView {
            mode: pico_ipc::control::ActiveStreamingMode::VrStereo,
            encoder_backend: "Vulkan Video".to_owned(),
            codec_name: "H.264".to_owned(),
            visible_width: 1920,
            visible_height: 1920,
            coded_width: 1920,
            coded_height: 1920,
            active_video_tracks: 2,
            push_fps: 90.0,
            push_bitrate_kbps: 61_440,
            target_bitrate_kbps: 61_440,
            pushed_frame_count: 540,
            udp_probe_rtt_us: 3_900,
            udp_probe_loss_ratio: 0.005,
            udp_probe_active: true,
            desktop_displays: Vec::new(),
            abr_active: false,
            abr_ceiling_bitrate_kbps: 61_440,
            abr_qos_ratio: 0.95,
            ..pico_ipc::control::StreamingTelemetryView::default()
        },
        ..DaemonStateView::default()
    };

    let ack = ControlServerMessage::HandshakeAck(Box::new(ControlHandshakeAck {
        negotiated_version: IpcVersion::CURRENT,
        initial_state: view.clone(),
    }));
    let json = serde_json::to_string(&ack).unwrap();
    let decoded: ControlServerMessage = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, ack);

    // Lossless alpha_enabled preserved inside DaemonStateView even when developer_mode is false
    if let ControlServerMessage::HandshakeAck(inner) = decoded {
        assert!(!inner.initial_state.streaming_settings.developer_mode);
        assert!(inner.initial_state.streaming_settings.alpha_enabled);
        assert!(inner.initial_state.openxr_runtime.is_pico_active);
        assert!(inner.initial_state.openxr_runtime.can_rollback);
        assert_eq!(inner.initial_state.tracking_telemetry.session_generation, 7);
        assert_eq!(
            inner.initial_state.tracking_telemetry.published_pose_count,
            12_345
        );
    } else {
        panic!("unexpected message");
    }

    // Backward-compatible deserialization when new DesktopPortalCapabilities fields are omitted
    assert!(
        view.host_capabilities
            .desktop_portal
            .supports_desktop_input_injection()
    );
    assert!(
        view.host_capabilities
            .desktop_portal
            .supports_host_input_capture()
    );
    assert!(
        !view
            .host_capabilities
            .desktop_portal
            .supports_virtual_display()
    );

    let mut dp_val = serde_json::to_value(&view.host_capabilities.desktop_portal).unwrap();
    let dp_obj = dp_val.as_object_mut().unwrap();
    dp_obj.remove("wayland_image_copy_capture");
    dp_obj.remove("wayland_wlr_screencopy");
    dp_obj.remove("wayland_virtual_pointer");
    dp_obj.remove("wayland_virtual_keyboard");
    dp_obj.remove("uinput_writable");
    dp_obj.remove("evdev_input_capture");
    dp_obj.remove("compositor_virtual_output_ipc");
    let legacy_dp: DesktopPortalCapabilities = serde_json::from_value(dp_val).unwrap();
    assert!(!legacy_dp.wayland_image_copy_capture);
    assert!(!legacy_dp.wayland_wlr_screencopy);
    assert!(!legacy_dp.wayland_virtual_pointer);
    assert!(!legacy_dp.wayland_virtual_keyboard);
    assert!(!legacy_dp.uinput_writable);
    assert!(!legacy_dp.evdev_input_capture);
    assert!(!legacy_dp.compositor_virtual_output_ipc);
    assert!(!legacy_dp.supports_desktop_input_injection());
    assert!(!legacy_dp.supports_host_input_capture());
    assert!(!legacy_dp.supports_virtual_display());

    // Backward-compatible deserialization when new TrackingTelemetryView fields are omitted
    let mut trk_val = serde_json::to_value(&view.tracking_telemetry).unwrap();
    let trk_obj = trk_val.as_object_mut().unwrap();
    trk_obj.remove("clock_synced");
    trk_obj.remove("clock_drift_ns");
    trk_obj.remove("face_tracking_active");
    let legacy_trk: TrackingTelemetryView = serde_json::from_value(trk_val).unwrap();
    assert!(!legacy_trk.clock_synced);
    assert_eq!(legacy_trk.clock_drift_ns, 0);
    assert!(!legacy_trk.face_tracking_active);

    // Friendly headset name re-export available via pico_ipc::control
    assert_eq!(
        pico_ipc::control::friendly_headset_name("swan"),
        "PICO Space Pro"
    );
    assert_eq!(
        pico_ipc::control::friendly_headset_name("B3110"),
        "PICO Space Pro"
    );
    assert_eq!(pico_ipc::control::friendly_headset_name(""), "PICO Headset");

    // Backward-compatible deserialization when new DaemonStateView fields are omitted
    let mut raw_value = serde_json::to_value(&view).unwrap();
    let obj = raw_value.as_object_mut().unwrap();
    obj.remove("openxr_runtime");
    obj.remove("tracking_telemetry");
    obj.remove("streaming_telemetry");
    let legacy_view: DaemonStateView = serde_json::from_value(raw_value).unwrap();
    assert_eq!(
        legacy_view.openxr_runtime,
        OpenXrRuntimeActivationView::default()
    );
    assert_eq!(
        legacy_view.tracking_telemetry,
        TrackingTelemetryView::default()
    );
    assert_eq!(
        legacy_view.streaming_telemetry,
        pico_ipc::control::StreamingTelemetryView::default()
    );

    // Separate lossy diagnostic frame carries dropped_logs counter
    let diag = ControlServerMessage::Diagnostic(DiagnosticFrame::LogBatch {
        dropped_logs: 17,
        entries: Vec::new(),
    });
    let diag_json = serde_json::to_string(&diag).unwrap();
    let diag_back: ControlServerMessage = serde_json::from_str(&diag_json).unwrap();
    assert_eq!(diag_back, diag);

    // High-frequency TrackingTelemetry diagnostic frame roundtrip
    let trk_diag = ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
        timestamp: WallUnixMs::from_raw_ms(1_700_000_000_123),
        telemetry: view.tracking_telemetry.clone(),
    });
    let trk_json = serde_json::to_string(&trk_diag).unwrap();
    let trk_back: ControlServerMessage = serde_json::from_str(&trk_json).unwrap();
    assert_eq!(trk_back, trk_diag);

    // Re-exported math helper works without pico-protocol dependency
    assert_eq!(sharpen_ui_pct_to_wire(99).unwrap(), 0.95);
}

#[test]
fn control_frame_encode_decode_handles_partial_sticky_and_oversized_frames() {
    let msg1 = ControlClientMessage::Handshake(ControlHandshake {
        client_version: IpcVersion::CURRENT,
        initial_log_level: DiagnosticLogLevel::Debug,
    });
    let msg2 = ControlClientMessage::Request {
        request_id: 41,
        command: ControlCommand::SetLogLevel {
            min_level: DiagnosticLogLevel::Trace,
        },
    };
    let msg3 = ControlClientMessage::Request {
        request_id: 42,
        command: ControlCommand::ConnectManualPeer {
            peer_ip: "192.168.1.50".to_owned(),
            peer_port: Some(29345),
        },
    };
    let msg4 = ControlClientMessage::Request {
        request_id: 43,
        command: ControlCommand::SetSystemOpenXrRuntime {
            activate_pico: true,
        },
    };

    let f1 = encode_control_frame(&msg1).unwrap();
    let f2 = encode_control_frame(&msg2).unwrap();
    let f3 = encode_control_frame(&msg3).unwrap();
    let f4 = encode_control_frame(&msg4).unwrap();

    // Verify 4-byte BE length prefix matches payload byte length
    let f1_declared = u32::from_be_bytes([f1[0], f1[1], f1[2], f1[3]]) as usize;
    assert_eq!(f1_declared, f1.len() - 4);

    // Half-packet test: feed byte-by-byte and verify buffer is never prematurely consumed
    let mut rx = BytesMut::new();
    assert_eq!(
        try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
        None
    );
    for (idx, &byte) in f1.iter().enumerate() {
        rx.put_u8(byte);
        if idx + 1 < f1.len() {
            let len_before = rx.len();
            assert_eq!(
                try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
                None
            );
            assert_eq!(rx.len(), len_before, "半包场景下不得消费缓冲区");
        }
    }
    assert_eq!(
        try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
        Some(msg1.clone())
    );
    assert!(rx.is_empty());

    // Sticky-packet test: 3 full frames + partial 4th frame in one buffer
    rx.extend_from_slice(&f2);
    rx.extend_from_slice(&f3);
    rx.extend_from_slice(&f4[..f4.len() - 3]);

    assert_eq!(
        try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
        Some(msg2)
    );
    assert_eq!(
        try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
        Some(msg3)
    );
    let remaining_partial = rx.len();
    assert_eq!(remaining_partial, f4.len() - 3);
    assert_eq!(
        try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
        None
    );
    assert_eq!(rx.len(), remaining_partial);

    // Complete 4th frame
    rx.extend_from_slice(&f4[f4.len() - 3..]);
    assert_eq!(
        try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
        Some(msg4)
    );
    assert!(rx.is_empty());

    // Oversized header must fail immediately even when body bytes have not arrived
    let mut bad_hdr = BytesMut::new();
    bad_hdr.put_u32((MAX_IPC_FRAME_LEN + 1) as u32);
    let err = try_decode_control_frame::<ControlClientMessage>(&mut bad_hdr).unwrap_err();
    assert!(matches!(
        err,
        IpcError::FrameTooLarge {
            len,
            max: MAX_IPC_FRAME_LEN
        } if len == MAX_IPC_FRAME_LEN + 1
    ));

    // Oversized encode must fail with FrameTooLarge
    let oversized_payload = "x".repeat(MAX_IPC_FRAME_LEN + 16);
    let encode_err = encode_control_frame(&oversized_payload).unwrap_err();
    assert!(matches!(
        encode_err,
        IpcError::FrameTooLarge {
            len,
            max: MAX_IPC_FRAME_LEN
        } if len > MAX_IPC_FRAME_LEN
    ));

    // Single log diagnostic helper roundtrip through framing
    let single_log = ControlServerMessage::Diagnostic(DiagnosticFrame::single_log(
        5,
        DiagnosticLogEntry {
            timestamp: WallUnixMs::from_raw_ms(1_700_000_000_000),
            level: DiagnosticLogLevel::Warn,
            target: "pico_agent::control".to_owned(),
            message: "日志队列已发生背压丢弃".to_owned(),
        },
    ));
    let encoded_log = encode_control_frame(&single_log).unwrap();
    let mut log_buf = BytesMut::from(&encoded_log[..]);
    assert_eq!(
        try_decode_control_frame::<ControlServerMessage>(&mut log_buf).unwrap(),
        Some(single_log)
    );
}

#[test]
fn diagnostic_log_level_default_ordering_and_handshake_default() {
    assert_eq!(DiagnosticLogLevel::default(), DiagnosticLogLevel::Warn);

    let levels = [
        DiagnosticLogLevel::Trace,
        DiagnosticLogLevel::Debug,
        DiagnosticLogLevel::Info,
        DiagnosticLogLevel::Warn,
        DiagnosticLogLevel::Error,
    ];

    for (i, &threshold) in levels.iter().enumerate() {
        for (j, &event) in levels.iter().enumerate() {
            assert_eq!(
                threshold.allows(event),
                j >= i,
                "threshold={threshold:?} allows({event:?}) 应为 {}",
                j >= i
            );
        }
    }

    // Legacy handshake JSON omitting initial_log_level defaults to Warn
    let legacy_hs_json = r#"{"client_version":{"major":2,"minor":0}}"#;
    let parsed_hs: ControlHandshake = serde_json::from_str(legacy_hs_json).unwrap();
    assert_eq!(parsed_hs.client_version, IpcVersion::new(2, 0));
    assert_eq!(parsed_hs.initial_log_level, DiagnosticLogLevel::Warn);

    // Explicit handshake and ConnectManualPeer(None) / SetSystemOpenXrRuntime(false) roundtrip
    let cmds = vec![
        ControlCommand::SetLogLevel {
            min_level: DiagnosticLogLevel::Warn,
        },
        ControlCommand::ConnectManualPeer {
            peer_ip: "192.168.50.16".to_owned(),
            peer_port: None,
        },
        ControlCommand::SetSystemOpenXrRuntime {
            activate_pico: false,
        },
        ControlCommand::ShutdownAgent,
    ];
    for cmd in cmds {
        let encoded = encode_control_frame(&cmd).unwrap();
        let mut buf = BytesMut::from(&encoded[..]);
        let decoded: ControlCommand = try_decode_control_frame(&mut buf).unwrap().unwrap();
        assert_eq!(decoded, cmd);
    }
}

#[test]
fn parse_manual_peer_endpoint_validates_ipv4_and_optional_port() {
    assert_eq!(
        parse_manual_peer_endpoint("192.168.1.50").unwrap(),
        (Ipv4Addr::new(192, 168, 1, 50), None)
    );
    assert_eq!(
        parse_manual_peer_endpoint("  192.168.1.50:29345 \t\n").unwrap(),
        (Ipv4Addr::new(192, 168, 1, 50), Some(29345))
    );
    assert_eq!(
        parse_manual_peer_endpoint("127.0.0.1:1").unwrap(),
        (Ipv4Addr::LOCALHOST, Some(1))
    );
    assert_eq!(
        parse_manual_peer_endpoint("10.0.0.2:65535").unwrap(),
        (Ipv4Addr::new(10, 0, 0, 2), Some(65535))
    );

    let invalid_cases = [
        "",
        "   \t\n ",
        "::1",
        "[::1]",
        "[::1]:29345",
        "fe80::1",
        "localhost",
        "pico.local",
        "pico.local:29345",
        "192.168.1.256",
        "192.168.1",
        "192.168.1.50/24",
        "http://192.168.1.50:29345",
        "192.168.1.50:",
        "192.168.1.50:0",
        "192.168.1.50:0000",
        "192.168.1.50:65536",
        "192.168.1.50:99999999999",
        "192.168.1.50:+29345",
        "192.168.1.50:-1",
        "192.168.1.50:abc",
        "192.168.1.50: 29345",
        "192.168.1.50:29345:1",
    ];

    for bad in invalid_cases {
        assert!(
            parse_manual_peer_endpoint(bad).is_err(),
            "应当拒绝非法手动端点输入: {bad:?}"
        );
    }
}

#[test]
fn streaming_telemetry_diagnostic_frame_and_shm_optical_facial_roundtrip() {
    use pico_ipc::control::{
        ActiveStreamingMode, ControlServerMessage, DiagnosticFrame, StreamingTelemetryView,
    };
    use pico_ipc::shm::{
        EyeFovRad, FacialSimulationState, OPTICAL_FLAG_FLOOR_HEIGHT_VALID, OPTICAL_FLAG_FOV_VALID,
        OPTICAL_FLAG_IPD_VALID, OPTICAL_FLAG_VIEW_LOCATIONS_VALID, OpticalConfigData,
        PoseFrameData, Posef, Quatf, TrackingShmReader, TrackingShmWriter, Vec3f,
    };
    use pico_ipc::time::{MonotonicNs, WallUnixMs};

    let st_diag = ControlServerMessage::Diagnostic(DiagnosticFrame::StreamingTelemetry {
        timestamp: WallUnixMs::from_raw_ms(1_700_000_000_555),
        telemetry: Box::new(StreamingTelemetryView {
            mode: ActiveStreamingMode::Desktop,
            encoder_backend: "Vulkan Video".to_owned(),
            codec_name: "HEVC".to_owned(),
            visible_width: 3840,
            visible_height: 2160,
            coded_width: 3840,
            coded_height: 2176,
            active_video_tracks: 1,
            push_fps: 60.0,
            push_bitrate_kbps: 79_500,
            target_bitrate_kbps: 81_920,
            pushed_frame_count: 120,
            udp_probe_rtt_us: 3_200,
            udp_probe_loss_ratio: 0.0,
            udp_probe_active: true,
            desktop_displays: Vec::new(),
            abr_active: true,
            abr_ceiling_bitrate_kbps: 81_920,
            abr_qos_ratio: 0.92,
            ..StreamingTelemetryView::default()
        }),
    });
    let raw = serde_json::to_string(&st_diag).unwrap();
    let back: ControlServerMessage = serde_json::from_str(&raw).unwrap();
    assert_eq!(back, st_diag);

    // 缺少 ABR 字段的旧版 StreamingTelemetryView JSON 保持向后兼容反序列化
    let mut st_val = serde_json::to_value(StreamingTelemetryView {
        mode: ActiveStreamingMode::Desktop,
        encoder_backend: "Vulkan Video".to_owned(),
        codec_name: "HEVC".to_owned(),
        visible_width: 1920,
        visible_height: 1080,
        coded_width: 1920,
        coded_height: 1088,
        active_video_tracks: 1,
        push_fps: 60.0,
        push_bitrate_kbps: 20_000,
        target_bitrate_kbps: 25_000,
        pushed_frame_count: 60,
        udp_probe_rtt_us: 2_000,
        udp_probe_loss_ratio: 0.0,
        udp_probe_active: true,
        desktop_displays: Vec::new(),
        abr_active: true,
        abr_ceiling_bitrate_kbps: 40_000,
        abr_qos_ratio: 0.85,
        ..StreamingTelemetryView::default()
    })
    .unwrap();
    let st_obj = st_val.as_object_mut().unwrap();
    st_obj.remove("abr_active");
    st_obj.remove("abr_ceiling_bitrate_kbps");
    st_obj.remove("abr_qos_ratio");
    let legacy_st: StreamingTelemetryView = serde_json::from_value(st_val).unwrap();
    assert!(!legacy_st.abr_active);
    assert_eq!(legacy_st.abr_ceiling_bitrate_kbps, 0);
    assert_eq!(legacy_st.abr_qos_ratio, 0.0);

    let writer = TrackingShmWriter::create("pico-opt-facial-test").unwrap();
    let ro_fd = writer.export_readonly_fd().unwrap();
    let reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();

    assert!(reader.read_optical_config().is_none());
    writer.set_session_gen(5);
    assert!(reader.read_optical_config().is_none());

    let optical = OpticalConfigData {
        left_fov: EyeFovRad {
            angle_left: -0.916_273,
            angle_right: 0.741_741,
            angle_up: 0.752_371,
            angle_down: -0.752_371,
        },
        right_fov: EyeFovRad {
            angle_left: -0.741_741,
            angle_right: 0.916_273,
            angle_up: 0.752_371,
            angle_down: -0.752_371,
        },
        left_view_pose: Posef {
            orientation: Quatf {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                w: 1.0,
            },
            position: Vec3f {
                x: -0.031_45,
                y: 0.0,
                z: 0.0,
            },
        },
        right_view_pose: Posef {
            orientation: Quatf {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                w: 1.0,
            },
            position: Vec3f {
                x: 0.031_45,
                y: 0.0,
                z: 0.0,
            },
        },
        ipd_meters: 0.0629,
        floor_height_meters: -1.52,
        flags: OPTICAL_FLAG_FOV_VALID
            | OPTICAL_FLAG_IPD_VALID
            | OPTICAL_FLAG_VIEW_LOCATIONS_VALID
            | OPTICAL_FLAG_FLOOR_HEIGHT_VALID,
        _pad: 0,
    };
    writer.update_optical_config(5, &optical);
    // 写入光学参数绝不能触碰 published_pose_count
    assert_eq!(reader.read_link_telemetry().published_pose_count, 0);
    assert_eq!(reader.read_optical_config().unwrap(), optical);

    // 发布带 52 维面捕与头显原始单调纳秒时间戳的位姿帧
    let mut facial = FacialSimulationState {
        tracking_mode: 1,
        upper_face_valid: 1,
        lower_face_valid: 1,
        active: 1,
        ..FacialSimulationState::default()
    };
    facial.weights[7] = 0.85;
    facial.weights[28] = 0.92;
    let pose = PoseFrameData {
        sample_time: MonotonicNs::from_raw_ns(123_456_789),
        facial,
        headset_timestamp_ns: 106_739_308_632_249,
        ..PoseFrameData::default()
    };
    writer.publish_pose(5, &pose);
    let read_pose = reader.read_latest_pose().unwrap();
    assert_eq!(read_pose.facial.weights[7], 0.85);
    assert_eq!(read_pose.facial.weights[28], 0.92);
    assert_eq!(read_pose.headset_timestamp_ns, 106_739_308_632_249);

    // 清空会话后光学槽也必须立即失效
    writer.clear_session();
    assert!(reader.read_optical_config().is_none());
    assert!(reader.read_latest_pose().is_none());
}
