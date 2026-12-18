use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event, encode_ch1_event};
use pico_protocol::config::StreamingSettings;
use pico_protocol::frame::{encode_mux_frame_bytes, try_decode_mux_frame};
use pico_protocol::media::{
    ANNEX_B_START_CODE_4, IDR_REQUEST_PAYLOAD, PUPB_REQUEST_MTU_LEN, PUPB_REQUEST_SMALL_LEN,
    PUPB_RESPONSE_LEN, UdpProbeRequest, UdpProbeResponse, VIDEO_FRAME_HEADER_LEN, VideoFrameHeader,
    align_hevc_dim_64, align_hevc_height_64, compute_auto_rate_panel_qos_ratio,
    compute_desktop_bitrate_kbps, compute_udp_probe_loss_ratio, encode_audio_session_config_json,
    encode_auto_rate_panel_json, encode_desktop_session_config_json, encode_idr_request_mux_frame,
    encode_video_frame_payload, encode_video_mux_frame,
    encode_vr_game_session_config_json_with_bit_depth, is_idr_request_payload, negate_quat_xyzw,
    quantize_foveation_coord, snap_foveation_uv_for_render_dim, split_video_frame_payload,
};
use pico_protocol::messages::{
    AudioCodecParam, AudioTrack, ChangeBodyTrackingStateEvent, ChangeConfigEvent,
    ChangeDisplayStreamingParamRequest, ChangeDisplayStreamingParamResponse,
    ChangeFaceTrackingStateEvent, ChangeHandTrackingStateEvent, ConnectionType, ControlTrack,
    DEFAULT_SESSION_NAME, DEFAULT_STREAM_FRAMING_MODE, DEFAULT_UDP_PROBE_MODE, DisplayResolution,
    DisplayStreamStat, DisplayStreamingParam, EventMessage, LaunchSteamVrRequest,
    LaunchSteamVrResponse, MOTION_ACTION_HOVER_MOVE, MotionEvent, MouseCursorStyleEvent, RpcResult,
    SessionActionType, SessionParam, SetStreamingSessionParamRequest,
    SetStreamingSessionParamResponse, StartDisplayStreamingRequest, StartSteamVrStreamingRequest,
    StartSteamVrStreamingResponse, SteamVrState, StopDisplayStreamingRequest,
    StopDisplayStreamingResponse, StreamFramingParam, StreamingDebugOptionsEvent, TrackDirection,
    TransportParam, UdpProbeParam, UpdateDesktopStreamingStatisticsEvent, UpdateSteamVrAppEvent,
    UpdateSteamVrStateEvent, VR_EYE_TRACK_LEFT, VR_EYE_TRACK_RIGHT, VideoCodecKind,
    VideoCodecParam, VideoTrack, XrShellInputButtonEvent,
};
use pico_protocol::tracking::{
    BinocularGazeData, ControllerButtonEvent, DevicePoseEvent, EYE_COMBINED_TRACKED,
    EYE_STATUS_FULL_TRACKED, EyeFov, EyeGazeData2D, EyeTrackingDataEvent, EyeTrackingDataKhr,
    FacialSimulationDataEvent, FovChangedEvent, HAND_AIM_STATUS_COMPUTED_VALID,
    HAND_AIM_STATUS_INDEX_PINCHING, HAND_JOINT_COUNT, HandAimState, HandInteractionAction,
    HandInteractionState, HandJoint, HandJointLocationsEvent, HandJointVelocity, HandPosef,
    IpdChangedEvent, PICO_BLEND_SHAPE_COUNT, PICO_BLEND_SHAPE_NAMES, PICO_VISEME_COUNT,
    PicoBlendShapeIndex, SESSION_CONTROL_NOTIFY_PREFIX, SessionControlEvent, SingleHandData,
    SyncManagerStatsEvent, TrackedDevicePose, TrackedDeviceType, UpdateLocalSpaceHeightEvent,
    ViewLocationsEvent, WireMotionParam, WireQuatf, WireVec2f, WireVec3f,
    decode_session_control_event, encode_session_control_event, encode_session_control_mux_frame,
};
use prost::Message;

#[test]
fn desktop_hevc_alignment_bitrate_and_qos_ratio_match_s09_observations() {
    assert_eq!(align_hevc_height_64(2160), 2176);
    assert_eq!(align_hevc_height_64(1440), 1472);
    assert_eq!(align_hevc_height_64(1600), 1600);
    assert_eq!(align_hevc_height_64(1080), 1088);
    assert_eq!(align_hevc_dim_64(3440), 3456);
    assert_eq!(align_hevc_dim_64(1366), 1408);
    assert_eq!(align_hevc_dim_64(3840), 3840);

    assert_eq!(compute_desktop_bitrate_kbps(3840, 2160, 60), 81_920);
    assert_eq!(compute_desktop_bitrate_kbps(2560, 1600, 60), 40_454);
    assert_eq!(compute_desktop_bitrate_kbps(2560, 1440, 90), 54_613);
    assert_eq!(compute_desktop_bitrate_kbps(3840, 2160, 90), 122_880);

    let ratio = compute_auto_rate_panel_qos_ratio(264_614, 60);
    assert!((ratio - 4.410_233_333_333_333).abs() < 1e-12);
    let panel_json = encode_auto_rate_panel_json(false, ratio, 81_920);
    let parsed: serde_json::Value = serde_json::from_str(&panel_json).unwrap();
    assert_eq!(parsed["autoRatePanel"]["active"], false);
    assert_eq!(parsed["autoRatePanel"]["targetKbps"], 81_920);

    let settings = StreamingSettings::default();
    let desktop_json: serde_json::Value =
        serde_json::from_str(&encode_desktop_session_config_json(&settings).unwrap()).unwrap();
    assert_eq!(desktop_json["privacyMode"], false);
    let audio_json: serde_json::Value =
        serde_json::from_str(&encode_audio_session_config_json(&settings).unwrap()).unwrap();
    assert_eq!(audio_json["changeDefaultMic"], true);
    let vr_json: serde_json::Value = serde_json::from_str(
        &encode_vr_game_session_config_json_with_bit_depth(
            &settings, 1920, 1920, 60, 90.0, "avc", 8,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(vr_json["codec"], "avc");
    assert_eq!(vr_json["resolution"]["width"], 1920);
    assert_eq!(vr_json["resolution"]["height"], 1920);
    assert_eq!(vr_json["bitrateMbps"], 60);
}

#[test]
fn video_frame_header_60b_matches_s10_real_hex_sample_and_fake_start_code_trap() {
    // S10 Ch 0x07 右眼 fidx = 1 实测 60B 包头 + 5B Annex-B 起始字节
    #[rustfmt::skip]
    let raw_payload: Vec<u8> = vec![
        // 00..04 (frame_index = 1 -> 恰好为 00 00 00 01 伪起始码！)
        0x00, 0x00, 0x00, 0x01,
        // 04..20 (quat xyzw, f32 LE)
        0x83, 0x08, 0xd7, 0x3d,
        0x74, 0x9f, 0xb8, 0x3e,
        0xd4, 0x3b, 0xad, 0xbd,
        0xf4, 0x44, 0x6c, 0x3f,
        // 20..32 (pos xyz, f32 LE)
        0x95, 0xa8, 0x8e, 0x3c,
        0x15, 0x11, 0x9e, 0x3f,
        0x49, 0x4d, 0x0f, 0x3e,
        // 32..40 (foveation uv, f32 LE)
        0xa0, 0xf9, 0xca, 0x3e,
        0xe7, 0x5c, 0x04, 0x3f,
        // 40..48 (pose_timestamp_ns, u64 BE)
        0x00, 0x00, 0x61, 0x14, 0x2e, 0x93, 0x18, 0xb9,
        // 48..60 (pose_age_ms=3, encode_duration_ms=2, render_duration_ns=1812504, u32 BE)
        0x00, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x00, 0x02,
        0x00, 0x1b, 0xa8, 0x18,
        // 60..65 (Annex-B H.264 Non-IDR P-Slice)
        0x00, 0x00, 0x00, 0x01, 0x61,
    ];

    let (hdr, bitstream) = split_video_frame_payload(&raw_payload).unwrap();
    assert_eq!(hdr.frame_index, 1);
    assert!((hdr.pose_quat_xyzw[0] - 0.105_00).abs() < 1e-4);
    assert!((hdr.pose_quat_xyzw[1] - 0.360_59).abs() < 1e-4);
    assert!((hdr.pose_quat_xyzw[2] - (-0.084_59)).abs() < 1e-4);
    assert!((hdr.pose_quat_xyzw[3] - 0.922_93).abs() < 1e-4);
    assert!((hdr.pose_pos_xyz[0] - 0.017_41).abs() < 1e-4);
    assert!((hdr.pose_pos_xyz[1] - 1.234_90).abs() < 1e-4);
    assert!((hdr.pose_pos_xyz[2] - 0.139_94).abs() < 1e-4);
    assert!((hdr.foveation_uv[0] - 0.396_44).abs() < 1e-4);
    assert!((hdr.foveation_uv[1] - 0.517_04).abs() < 1e-4);
    assert_eq!(hdr.timestamp_ns, 106_739_308_632_249);
    assert_eq!(hdr.send_ts_or_pose_age_ms, 3);
    assert_eq!(hdr.encode_duration_ms, 2);
    assert_eq!(hdr.render_duration_ms, 1_812_504);
    assert_eq!(bitstream, &[0x00, 0x00, 0x00, 0x01, 0x61]);

    // 精确回编码字节级一致
    let reencoded = encode_video_frame_payload(&hdr, bitstream);
    assert_eq!(reencoded.as_ref(), raw_payload.as_slice());

    // 验证 encode_duration_ms == 1 时偏移 [52..56] 同样出现 00 00 00 01 伪起始码而不影响 60B 固定切分
    let desktop_hdr = VideoFrameHeader::desktop(1, 983_324_678_600, 983_325, 1);
    let raw_desktop = desktop_hdr.encode();
    assert_eq!(&raw_desktop[0..4], &ANNEX_B_START_CODE_4);
    assert_eq!(&raw_desktop[4..40], &[0u8; 36]);
    assert_eq!(&raw_desktop[52..56], &ANNEX_B_START_CODE_4);
    assert_eq!(&raw_desktop[56..60], &[0u8; 4]);

    let mux =
        encode_video_mux_frame(0x05, &desktop_hdr, &[0x00, 0x00, 0x00, 0x01, 0x40, 0x01]).unwrap();
    let mut rx = bytes::BytesMut::from(mux.as_ref());
    let frame = try_decode_mux_frame(&mut rx).unwrap().unwrap();
    assert_eq!(frame.channel, 0x05);
    assert_eq!(frame.payload.len(), VIDEO_FRAME_HEADER_LEN + 6);
    let (dec_hdr, dec_bs) = split_video_frame_payload(&frame.payload).unwrap();
    assert_eq!(dec_hdr, desktop_hdr);
    assert_eq!(dec_bs, &[0x00, 0x00, 0x00, 0x01, 0x40, 0x01]);

    // 验证 vr_from_hmd_pose 原样正号 +q 与透传调用方按当前分辨率色度网格对齐后的注视点坐标
    let q = [0.1, -0.2, 0.3, 0.927_361_85];
    let snapped_1920 = [
        snap_foveation_uv_for_render_dim(0.624, 1920),
        snap_foveation_uv_for_render_dim(0.501, 1920),
    ];
    assert!((snapped_1920[0] - 160.0 / 256.0).abs() < 1e-6);
    assert!((snapped_1920[1] - 128.0 / 256.0).abs() < 1e-6);
    assert_eq!(quantize_foveation_coord(0.624), 160.0 / 256.0);
    // 验证 8 档典型分辨率按整数编码像素网格对齐：高清核左边界 coded_w * outer_slope * (u - 0.1875) 为精确整数像素
    for (render_dim, coded_w, outer_slope) in [
        (1920u32, 960.0f32, 0.8f32),
        (2208, 1104.0, 0.8),
        (2592, 1296.0, 0.8),
        (3120, 1300.0, 0.64),
        (4320, 1800.0, 0.64),
        (5184, 2160.0, 0.64),
    ] {
        for raw_u in [0.25f32, 0.5, 0.624, 0.78] {
            let snapped = snap_foveation_uv_for_render_dim(raw_u, render_dim);
            let lo_px = coded_w * outer_slope * (snapped - 0.1875);
            assert!(
                (lo_px - lo_px.round()).abs() < 1e-2,
                "dim={render_dim} raw_u={raw_u} snapped={snapped} lo_px={lo_px} must align to integer coded pixel"
            );
        }
    }
    let snapped_2208 = snap_foveation_uv_for_render_dim(0.624, 2208);
    let vr_hdr = VideoFrameHeader::vr_from_hmd_pose(
        42,
        q,
        [0.01, 1.52, -0.05],
        [snapped_2208, snapped_1920[1]],
        106_739_308_632_249,
        4,
        2,
        3,
    );
    assert_eq!(vr_hdr.pose_quat_xyzw, q);
    assert_eq!(negate_quat_xyzw(q), [-q[0], -q[1], -q[2], -q[3]]);
    assert_eq!(vr_hdr.render_duration_ms, 3);
    assert_eq!(vr_hdr.foveation_uv[0], snapped_2208);
    assert!((vr_hdr.foveation_uv[1] - 0.5).abs() < 1e-6);
}

#[test]
fn idr_request_2b_and_pupb_udp_probe_roundtrip() {
    assert!(is_idr_request_payload(&IDR_REQUEST_PAYLOAD));
    assert!(!is_idr_request_payload(&[0xBD, 0x02]));
    let mux = encode_idr_request_mux_frame(0x05).unwrap();
    assert_eq!(mux.as_ref(), &[0x05, 0x00, 0x00, 0x00, 0x02, 0xBD, 0x01]);

    let req64 = UdpProbeRequest {
        probe_session_id: 0x796e_f1a3_4b13_5c0c,
        seq: 1,
        pc_send_ts_ms: 983_379,
        mtu_probe: false,
    };
    let bytes64 = req64.encode();
    assert_eq!(bytes64.len(), PUPB_REQUEST_SMALL_LEN);
    assert_eq!(
        &bytes64[0..8],
        &[0x50, 0x55, 0x50, 0x42, 0x01, 0x01, 0x00, 0x00]
    );
    assert!(bytes64[28..].iter().all(|&b| b == 0));
    assert_eq!(UdpProbeRequest::decode(&bytes64).unwrap(), req64);

    let req1200 = UdpProbeRequest {
        probe_session_id: 0x074b_b1e9_3233_0e8e,
        seq: 4,
        pc_send_ts_ms: 990_000,
        mtu_probe: true,
    };
    let bytes1200 = req1200.encode();
    assert_eq!(bytes1200.len(), PUPB_REQUEST_MTU_LEN);
    assert_eq!(
        &bytes1200[0..8],
        &[0x50, 0x55, 0x50, 0x42, 0x01, 0x01, 0x01, 0x00]
    );
    assert!(bytes1200[28..].iter().all(|&b| b == 0));
    assert_eq!(UdpProbeRequest::decode(&bytes1200).unwrap(), req1200);

    let resp = UdpProbeResponse {
        probe_session_id: 0x796e_f1a3_4b13_5c0c,
        echo_seq: 10,
        echo_pc_send_ts_ms: 984_279,
        rx_cumulative_bytes: 640,
        rx_cumulative_pkts: 10,
    };
    let resp_bytes = resp.encode();
    assert_eq!(resp_bytes.len(), PUPB_RESPONSE_LEN);
    assert_eq!(
        &resp_bytes[0..8],
        &[0x50, 0x55, 0x50, 0x42, 0x01, 0x02, 0x00, 0x00]
    );
    assert_eq!(UdpProbeResponse::decode(&resp_bytes).unwrap(), resp);

    assert_eq!(compute_udp_probe_loss_ratio(100, 100), 0.0);
    assert!((compute_udp_probe_loss_ratio(100, 95) - 0.05).abs() < 1e-6);
    assert_eq!(compute_udp_probe_loss_ratio(0, 0), 0.0);
}

#[test]
fn set_streaming_session_param_three_forms_and_ch1_tag_traps() {
    let base_audio = vec![
        AudioTrack {
            track_id: "LvWrM51A".to_owned(),
            codec_param: Some(AudioCodecParam::default_pcm_48k_stereo()),
            transport: Some(TransportParam {
                connection_type: ConnectionType::Tcp.as_i32(),
                direction: TrackDirection::Send.as_i32(),
                channel_id: 2,
            }),
            framing: Some(StreamFramingParam {
                mode: DEFAULT_STREAM_FRAMING_MODE,
            }),
        },
        AudioTrack {
            track_id: "ZX5vM4Tv".to_owned(),
            codec_param: Some(AudioCodecParam::default_pcm_48k_stereo()),
            transport: Some(TransportParam {
                connection_type: ConnectionType::Tcp.as_i32(),
                direction: TrackDirection::Recv.as_i32(),
                channel_id: 3,
            }),
            framing: Some(StreamFramingParam {
                mode: DEFAULT_STREAM_FRAMING_MODE,
            }),
        },
    ];
    let base_ctrl = Some(ControlTrack {
        track_id: "4pfRroGi".to_owned(),
        transport: Some(TransportParam {
            connection_type: ConnectionType::Tcp.as_i32(),
            direction: TrackDirection::Duplex.as_i32(),
            channel_id: 4,
        }),
    });

    // 1) 桌面态 SetStreamingSessionParamRequest
    let desktop_req = SetStreamingSessionParamRequest {
        request_id: "tTugnlbs".to_owned(),
        action_type: SessionActionType::Desktop.as_i32(),
        session_param: Some(SessionParam {
            session_id: "L2QMW8gC".to_owned(),
            session_name: DEFAULT_SESSION_NAME.to_owned(),
            audio_tracks: base_audio.clone(),
            video_tracks: vec![VideoTrack {
                track_id: "hKX8FISC".to_owned(),
                display_or_eye_name: "359063537".to_owned(),
                codec_param: Some(VideoCodecParam {
                    codec: VideoCodecKind::Hevc.as_i32(),
                    coded_width: 3840,
                    coded_height: 2176,
                    bitrate_kbps: 81_920,
                    frame_rate: 60,
                    ..Default::default()
                }),
                transport: Some(TransportParam {
                    connection_type: ConnectionType::Tcp.as_i32(),
                    direction: TrackDirection::Send.as_i32(),
                    channel_id: 5,
                }),
                framing: Some(StreamFramingParam {
                    mode: DEFAULT_STREAM_FRAMING_MODE,
                }),
                src_width: 3840,
                src_height: 2160,
                display_width: 3840,
                display_height: 2160,
            }],
            control_track: base_ctrl.clone(),
            udp_probe: Some(UdpProbeParam {
                port: 61_863,
                probe_session_id: 0x796e_f1a3_4b13_5c0c,
                mode_or_version: DEFAULT_UDP_PROBE_MODE,
            }),
        }),
        config_json:
            r#"{"clipboard":false,"mipmapBias":-0.25,"privacyMode":false,"sharpenRate":0}"#
                .to_owned(),
        audio_config_json: r#"{"bypass":false}"#.to_owned(),
    };
    let enc = encode_ch1_event(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamRequest(Box::new(desktop_req.clone())),
    ));
    assert_eq!(
        decode_ch1_event(&enc).unwrap(),
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(Box::new(
            desktop_req
        )))
    );

    // 2) 过渡态 SetStreamingSessionParamRequest (action_type=0 省略, 无 video_tracks/udp_probe/203/204)
    let transition_req = SetStreamingSessionParamRequest {
        request_id: "tr000001".to_owned(),
        action_type: SessionActionType::Transition.as_i32(),
        session_param: Some(SessionParam {
            session_id: "L2QMW8gC".to_owned(),
            session_name: DEFAULT_SESSION_NAME.to_owned(),
            audio_tracks: base_audio.clone(),
            video_tracks: Vec::new(),
            control_track: base_ctrl.clone(),
            udp_probe: None,
        }),
        config_json: String::new(),
        audio_config_json: String::new(),
    };
    let enc_tr = encode_ch1_event(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamRequest(Box::new(transition_req.clone())),
    ));
    let dec_tr = decode_ch1_event(&enc_tr).unwrap();
    assert_eq!(
        dec_tr,
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(Box::new(
            transition_req
        )))
    );

    // 3) VR 双目态 SetStreamingSessionParamResponse（无 102 RpcResult）
    let vr_resp = SetStreamingSessionParamResponse {
        request_id: "vr000001".to_owned(),
        action_type: SessionActionType::SteamVr.as_i32(),
        session_param: Some(SessionParam {
            session_id: "L2QMW8gC".to_owned(),
            session_name: DEFAULT_SESSION_NAME.to_owned(),
            audio_tracks: base_audio,
            video_tracks: vec![
                VideoTrack {
                    track_id: "eyeL0001".to_owned(),
                    display_or_eye_name: VR_EYE_TRACK_LEFT.to_owned(),
                    codec_param: Some(VideoCodecParam {
                        codec: VideoCodecKind::Avc.as_i32(),
                        coded_width: 960,
                        coded_height: 960,
                        bitrate_kbps: 30_720,
                        frame_rate: 72,
                        ..Default::default()
                    }),
                    transport: Some(TransportParam {
                        connection_type: ConnectionType::Tcp.as_i32(),
                        direction: TrackDirection::Recv.as_i32(),
                        channel_id: 5,
                    }),
                    framing: Some(StreamFramingParam {
                        mode: DEFAULT_STREAM_FRAMING_MODE,
                    }),
                    src_width: 1920,
                    src_height: 1920,
                    display_width: 960,
                    display_height: 960,
                },
                VideoTrack {
                    track_id: "eyeR0001".to_owned(),
                    display_or_eye_name: VR_EYE_TRACK_RIGHT.to_owned(),
                    codec_param: Some(VideoCodecParam {
                        codec: VideoCodecKind::Avc.as_i32(),
                        coded_width: 960,
                        coded_height: 960,
                        bitrate_kbps: 30_720,
                        frame_rate: 72,
                        ..Default::default()
                    }),
                    transport: Some(TransportParam {
                        connection_type: ConnectionType::Tcp.as_i32(),
                        direction: TrackDirection::Recv.as_i32(),
                        channel_id: 7,
                    }),
                    framing: Some(StreamFramingParam {
                        mode: DEFAULT_STREAM_FRAMING_MODE,
                    }),
                    src_width: 1920,
                    src_height: 1920,
                    display_width: 960,
                    display_height: 960,
                },
            ],
            control_track: Some(ControlTrack {
                track_id: "4pfRroGi".to_owned(),
                transport: Some(TransportParam {
                    connection_type: ConnectionType::Tcp.as_i32(),
                    direction: TrackDirection::Duplex.as_i32(),
                    channel_id: 6,
                }),
            }),
            udp_probe: Some(UdpProbeParam {
                port: 50_237,
                probe_session_id: 0x074b_b1e9_3233_0e8e,
                mode_or_version: DEFAULT_UDP_PROBE_MODE,
            }),
        }),
    };
    let enc_vr = encode_ch1_event(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(vr_resp.clone())),
    ));
    assert_eq!(
        decode_ch1_event(&enc_vr).unwrap(),
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            vr_resp
        )))
    );

    // 4) 验证关键 tag 陷阱：StartDisplayStreamingRequest (tag 102) vs ChangeDisplayStreamingParamRequest (tag 201)
    let param = DisplayStreamingParam {
        display_id: "359063537".to_owned(),
        resolution: Some(DisplayResolution {
            width: 2560.0,
            height: 1600.0,
            scale: 1.0,
        }),
        frame_rate: 60,
        bitrate_kbps: 40_454,
        reason: None,
        capture_resolution: Some(DisplayResolution {
            width: 2560.0,
            height: 1600.0,
            scale: 0.0,
        }),
    };
    let start_bytes = StartDisplayStreamingRequest {
        request_id: "req1".to_owned(),
        streaming_params: vec![param.clone()],
    }
    .encode_to_vec();
    let change_bytes = ChangeDisplayStreamingParamRequest {
        request_id: "req1".to_owned(),
        streaming_params: vec![param.clone()],
    }
    .encode_to_vec();
    assert_ne!(start_bytes, change_bytes);
    // tag 201 wire key = (201 << 3) | 2 = 1610 = 0xCA 0x0C
    assert!(change_bytes.windows(2).any(|w| w == [0xCA, 0x0C]));

    // 5) LaunchSteamVRResponse tag 201 RpcResult 陷阱
    let launch_resp = LaunchSteamVrResponse {
        request_id: "l001".to_owned(),
        result: Some(RpcResult::success()),
    };
    let launch_raw = launch_resp.encode_to_vec();
    assert!(launch_raw.windows(2).any(|w| w == [0xCA, 0x0C]));
    let launch_env = encode_ch1_event(&Ch1EventEnvelope::Auth(
        AuthCh1Event::LaunchSteamVrResponse(launch_resp.clone()),
    ));
    assert_eq!(
        decode_ch1_event(&launch_env).unwrap(),
        Ch1EventEnvelope::Auth(AuthCh1Event::LaunchSteamVrResponse(launch_resp))
    );

    // 6) 追踪开关事件空体与精确字节（S10b: 08 01 / 08 01 10 01）
    assert!(
        ChangeBodyTrackingStateEvent { enabled: 0 }
            .encode_to_vec()
            .is_empty()
    );
    assert!(
        ChangeHandTrackingStateEvent { enabled: 0 }
            .encode_to_vec()
            .is_empty()
    );
    assert_eq!(
        ChangeHandTrackingStateEvent { enabled: 1 }.encode_to_vec(),
        vec![0x08, 0x01]
    );
    assert_eq!(
        ChangeFaceTrackingStateEvent {
            enabled: 1,
            face_tracking_mode: 1,
        }
        .encode_to_vec(),
        vec![0x08, 0x01, 0x10, 0x01]
    );

    // 7) 其余阶段 2 Ch1 事件往返与 DisplayStreamStat 尾 `\0` 剥离
    let stats_ev = UpdateDesktopStreamingStatisticsEvent {
        total_rx_bitrate_kbps: 23_456,
        fps: 60,
        clock_offset_ms: 105_371_440,
        latency_or_decode_ms: 5,
        adjusted_ts_delta_ms: 104_388_110,
        display_stats: vec![DisplayStreamStat {
            display_id_nul: "359063537\0".to_owned(),
            max_target_bitrate_kbps: 98_304,
            target_fps: 60,
            clock_offset_ms: 105_371_440,
            last_frame_pc_ts_ms: 983_325,
            decode_or_net_ms: 5,
            adjusted_ts_delta_ms: 104_388_110,
            width: 3840,
            height: 2160,
            codec: VideoCodecKind::Hevc.as_i32(),
        }],
        active_flag_or_version: 1,
    };
    assert_eq!(stats_ev.display_stats[0].trimmed_display_id(), "359063537");

    let ch1_cases = vec![
        AuthCh1Event::StopDisplayStreamingRequest(StopDisplayStreamingRequest {
            request_id: "s1".to_owned(),
            reason_or_flag: 1,
            display_id: "359063537".to_owned(),
        }),
        AuthCh1Event::StopDisplayStreamingResponse(StopDisplayStreamingResponse {
            request_id: "s1".to_owned(),
            result: Some(RpcResult::success()),
        }),
        AuthCh1Event::ChangeDisplayStreamingParamRequest(ChangeDisplayStreamingParamRequest {
            request_id: "c1".to_owned(),
            streaming_params: vec![param.clone()],
        }),
        AuthCh1Event::ChangeDisplayStreamingParamResponse(ChangeDisplayStreamingParamResponse {
            request_id: "c1".to_owned(),
            result: Some(RpcResult::success()),
            streaming_params: vec![param],
        }),
        AuthCh1Event::UpdateDesktopStreamingStatistics(stats_ev),
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 106_388_861,
            display_id: "359063537".to_owned(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_HOVER_MOVE,
            norm_x: 0.42,
            norm_y: 0.68,
            axis_type: 0,
            axis_value: 0,
        }),
        AuthCh1Event::MouseCursorStyle(MouseCursorStyleEvent { cursor_style: 2 }),
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 167_495_990,
            source_type: 2,
            button_id: 10_004,
            active: false,
        }),
        AuthCh1Event::PchRequest(pico_protocol::messages::PchRequestEvent::enter(
            359_063_537,
            1.0,
            0.5,
        )),
        AuthCh1Event::PchRequest(pico_protocol::messages::PchRequestEvent::cancel()),
        AuthCh1Event::LaunchSteamVrRequest(LaunchSteamVrRequest {
            request_id: "l1".to_owned(),
        }),
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "v1".to_owned(),
        }),
        AuthCh1Event::StartSteamVrStreamingResponse(StartSteamVrStreamingResponse {
            request_id: "v1".to_owned(),
            result: Some(RpcResult::success()),
        }),
        AuthCh1Event::UpdateSteamVrState(UpdateSteamVrStateEvent {
            steamvr_state: SteamVrState::Streaming.as_i32(),
        }),
        AuthCh1Event::UpdateSteamVrApp(UpdateSteamVrAppEvent {
            state_or_valid: 1,
            app_title: "Out of SteamVR Home".to_owned(),
            app_key: "apprun:0".to_owned(),
        }),
        AuthCh1Event::ChangeBodyTrackingState(ChangeBodyTrackingStateEvent { enabled: 0 }),
        AuthCh1Event::ChangeHandTrackingState(ChangeHandTrackingStateEvent { enabled: 1 }),
        AuthCh1Event::ChangeFaceTrackingState(ChangeFaceTrackingStateEvent {
            enabled: 1,
            face_tracking_mode: 1,
        }),
        AuthCh1Event::StreamingDebugOptions(StreamingDebugOptionsEvent {
            mode: 2,
            pc_uptime_ms: 123_456,
        }),
    ];

    for ev in ch1_cases {
        let env = Ch1EventEnvelope::Auth(ev);
        let raw = encode_ch1_event(&env);
        assert_eq!(decode_ch1_event(&raw).unwrap(), env);
    }
}

#[test]
fn tracking_control_channel_0x20c9_and_wire_tag_traps() {
    // 1) EyeTrackingDataKhr (1=pos, 2=quat) vs HandPosef (1=quat, 2=pos) 字节级顺序反向校验
    let eye_pose = EyeTrackingDataKhr {
        position_m: Some(WireVec3f {
            x: 0.1,
            y: 1.5,
            z: -0.2,
        }),
        orientation_xyzw: Some(WireQuatf {
            qx: 0.0,
            qy: 0.0,
            qz: 0.0,
            qw: 1.0,
        }),
    };
    let hand_pose = HandPosef {
        orientation_xyzw: Some(WireQuatf {
            qx: 0.0,
            qy: 0.0,
            qz: 0.0,
            qw: 1.0,
        }),
        position_m: Some(WireVec3f {
            x: 0.1,
            y: 1.5,
            z: -0.2,
        }),
    };
    let eye_raw = eye_pose.encode_to_vec();
    let hand_raw = hand_pose.encode_to_vec();
    // EyeHeadPosef: tag 1 (0x0A) 长度为 15B (3 * (1+4)), tag 2 (0x12) 长度为 5B (仅 qw=1.0)
    assert_eq!(eye_raw[0], 0x0A);
    assert_eq!(eye_raw[1], 15);
    assert_eq!(eye_raw[17], 0x12);
    assert_eq!(eye_raw[18], 5);
    // HandPosef: tag 1 (0x0A) 长度为 5B (仅 qw=1.0), tag 2 (0x12) 长度为 15B (pos)
    assert_eq!(hand_raw[0], 0x0A);
    assert_eq!(hand_raw[1], 5);
    assert_eq!(hand_raw[7], 0x12);
    assert_eq!(hand_raw[8], 15);

    // 2) FovChangedEvent 线缆原生 OpenXR 弧度直通与非法视锥拒绝（真机实测值）
    let fov_ev = FovChangedEvent {
        eye_fovs: vec![
            EyeFov {
                eye_id: 1,
                angle_left: -0.916_273,
                angle_right: 0.741_741,
                angle_up: 0.752_371,
                angle_down: -0.752_371,
            },
            EyeFov {
                eye_id: 2,
                angle_left: -0.741_741,
                angle_right: 0.916_273,
                angle_up: 0.752_371,
                angle_down: -0.752_371,
            },
        ],
    };
    let left_rad = fov_ev.eye_fovs[0].to_radians_fov().unwrap();
    assert!((left_rad[0] - (-0.916_273)).abs() < 1e-6);
    assert!((left_rad[1] - 0.741_741).abs() < 1e-6);
    assert!((left_rad[2] - 0.752_371).abs() < 1e-6);
    assert!((left_rad[3] - (-0.752_371)).abs() < 1e-6);
    let right_rad = fov_ev.eye_fovs[1].to_radians_fov().unwrap();
    assert!((right_rad[0] - (-0.741_741)).abs() < 1e-6);
    assert!((right_rad[1] - 0.916_273).abs() < 1e-6);
    assert!(
        EyeFov {
            eye_id: 1,
            angle_left: -core::f32::consts::FRAC_PI_2,
            angle_right: 0.74,
            angle_up: 0.75,
            angle_down: -0.75,
        }
        .to_radians_fov()
        .is_none(),
        ">= pi/2 退化半视场角必须被拒绝"
    );

    // 3) SyncManagerStatsEvent.2 必须是 fixed64 (double LE, wire type 1 -> key = 0x11)
    let sync_ev = SyncManagerStatsEvent {
        hmd_vsync_timestamp_ns: 106_739_029_348_343,
        estimated_refresh_hz: 90.0,
        vsync_phase_or_interval_ns: 11_111_111,
    };
    let sync_raw = sync_ev.encode_to_vec();
    let hz_bytes = 90.0_f64.to_le_bytes();
    let mut expected_tag2 = Vec::with_capacity(9);
    expected_tag2.push(0x11);
    expected_tag2.extend_from_slice(&hz_bytes);
    assert!(sync_raw.windows(9).any(|w| w == expected_tag2.as_slice()));

    // 4) FacialSimulationDataEvent 52 维非字母序 packed float32 LE (208 B)
    assert_eq!(PICO_BLEND_SHAPE_NAMES.len(), PICO_BLEND_SHAPE_COUNT);
    assert_eq!(PicoBlendShapeIndex::EyeLookDownL.index(), 0);
    assert_eq!(PicoBlendShapeIndex::JawOpen.index(), 7);
    assert_eq!(PicoBlendShapeIndex::EyeBlinkL.index(), 28);
    assert_eq!(PicoBlendShapeIndex::EyeBlinkR.index(), 38);
    assert_eq!(PicoBlendShapeIndex::TongueOut.index(), 51);
    assert_eq!(PicoBlendShapeIndex::JawOpen.name(), "JawOpen");

    let mut expr = vec![0.0_f32; PICO_BLEND_SHAPE_COUNT];
    expr[PicoBlendShapeIndex::JawOpen.index()] = 0.85;
    expr[PicoBlendShapeIndex::EyeBlinkL.index()] = 0.92;
    expr[PicoBlendShapeIndex::EyeBlinkR.index()] = 0.94;
    let face_ev = FacialSimulationDataEvent {
        tracking_mode: 1,
        upper_face_valid: 1,
        lower_face_valid: 1,
        expression_weights_52: expr,
        lipsync_viseme_weights_20: vec![0.0_f32; PICO_VISEME_COUNT],
        timestamp_ns: 106_739_029_348_343,
    };
    assert_eq!(
        face_ev.expression_weights_52[PicoBlendShapeIndex::JawOpen.index()],
        0.85
    );
    assert_eq!(
        face_ev.expression_weights_52[PicoBlendShapeIndex::EyeBlinkL.index()],
        0.92
    );

    // 5) 26 关节手势 + 眼追 (NaN 瞳孔防护) + DevicePose + 光学事件全覆盖 0x20 0xC9 往返
    let mut joints = Vec::with_capacity(HAND_JOINT_COUNT);
    for idx in 0..HAND_JOINT_COUNT {
        joints.push(HandJoint {
            location_flags: 0x0F,
            pose: Some(HandPosef {
                orientation_xyzw: Some(WireQuatf {
                    qx: 0.0,
                    qy: 0.0,
                    qz: 0.0,
                    qw: 1.0,
                }),
                position_m: Some(WireVec3f {
                    x: -0.25 + idx as f32 * 0.005,
                    y: 1.15,
                    z: -0.35,
                }),
            }),
            radius_m: 0.015,
        });
    }
    let hand_ev = HandJointLocationsEvent {
        hands: vec![SingleHandData {
            is_active: 1,
            joint_locations: joints,
            joint_velocities: vec![HandJointVelocity {
                velocity_flags: 0x03,
                linear_velocity: Some(WireVec3f {
                    x: 0.12,
                    y: -0.05,
                    z: 0.03,
                }),
                angular_velocity: Some(WireVec3f {
                    x: 0.0,
                    y: 0.4,
                    z: 0.0,
                }),
            }],
            aim_state: Some(HandAimState {
                aim_status_flags: HAND_AIM_STATUS_COMPUTED_VALID | HAND_AIM_STATUS_INDEX_PINCHING,
                aim_pose: Some(hand_pose),
                index_pinch_strength: 0.88,
            }),
            interaction_state: Some(HandInteractionState {
                pinch_aim: Some(HandInteractionAction {
                    is_valid: true,
                    is_tracked: true,
                    is_ready: true,
                    analog_value: 0.88,
                    pose: Some(hand_pose),
                }),
                poke: None,
                pinch_value: None,
                grasp_value: None,
            }),
            hand_id: 1,
            timestamp_ns: 106_739_029_348_343,
        }],
    };

    let eye_ev = EyeTrackingDataEvent {
        timestamp_ns: 106_739_029_348_343,
        et_khr_available: true,
        et_khr: Some(eye_pose),
        eye_tracking_active: true,
        binocular_gaze_data: Some(BinocularGazeData {
            left_eye_status_mask: EYE_STATUS_FULL_TRACKED,
            right_eye_status_mask: EYE_STATUS_FULL_TRACKED,
            combined_status_mask: EYE_COMBINED_TRACKED,
            left_gaze_origin_m: Some(WireVec3f {
                x: -0.031,
                y: 0.0,
                z: 0.0,
            }),
            right_gaze_origin_m: Some(WireVec3f {
                x: 0.031,
                y: 0.0,
                z: 0.0,
            }),
            combined_gaze_origin_m: Some(WireVec3f {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            }),
            left_gaze_dir: Some(WireVec3f {
                x: 0.0,
                y: 0.0,
                z: -1.0,
            }),
            right_gaze_dir: Some(WireVec3f {
                x: 0.0,
                y: 0.0,
                z: -1.0,
            }),
            combined_gaze_dir: Some(WireVec3f {
                x: 0.0,
                y: 0.0,
                z: -1.0,
            }),
            left_eye_openness: 0.98,
            right_eye_openness: 0.97,
            left_pupil_diameter_mm: f32::NAN,
            right_pupil_diameter_mm: 3.8,
            reserved_14: Vec::new(),
            reserved_15: Vec::new(),
            legacy_lhs_gaze_dir: Some(WireVec3f {
                x: 0.0,
                y: 0.0,
                z: 1.0,
            }),
            legacy_gaze_valid: true,
            left_pupil_sensor_uv: Some(WireVec2f { u: 0.51, v: 0.49 }),
            right_pupil_sensor_uv: Some(WireVec2f { u: 0.49, v: 0.51 }),
        }),
        eye_gaze_2d: Some(EyeGazeData2D {
            left_gaze_x: 0.05,
            left_gaze_y: -0.02,
            right_gaze_x: -0.05,
            right_gaze_y: -0.02,
        }),
    };
    let gaze = eye_ev.binocular_gaze_data.as_ref().unwrap();
    assert!(gaze.finite_left_pupil_diameter_mm().is_none());
    assert_eq!(gaze.finite_right_pupil_diameter_mm(), Some(3.8));

    let events = vec![
        SessionControlEvent::ChangeConfig(ChangeConfigEvent {
            config_json_string: encode_auto_rate_panel_json(false, 4.5, 60_000),
        }),
        SessionControlEvent::DevicePose(DevicePoseEvent {
            poses: vec![TrackedDevicePose {
                device_type: TrackedDeviceType::HmdPrimary.as_i32(),
                sub_index: 0,
                is_valid: true,
                timestamp_ns: 106_739_029_348_343,
                position_m: Some(WireVec3f {
                    x: 0.02,
                    y: 1.54,
                    z: -0.10,
                }),
                orientation_xyzw: Some(WireQuatf {
                    qx: 0.0,
                    qy: 0.1,
                    qz: 0.0,
                    qw: 0.994_987_4,
                }),
                linear: Some(WireMotionParam {
                    velocity: Some(WireVec3f {
                        x: 0.1,
                        y: -0.2,
                        z: 0.3,
                    }),
                    acceleration: None,
                }),
                angular: Some(WireMotionParam {
                    velocity: Some(WireVec3f {
                        x: 0.01,
                        y: 0.02,
                        z: -0.03,
                    }),
                    acceleration: None,
                }),
                location_flags: 0x0F,
            }],
        }),
        SessionControlEvent::HandJointLocations(hand_ev),
        SessionControlEvent::FacialSimulationData(face_ev),
        SessionControlEvent::FovChanged(fov_ev),
        SessionControlEvent::IpdChanged(IpdChangedEvent { ipd_meters: 0.0629 }),
        SessionControlEvent::ViewLocations(ViewLocationsEvent {
            views: vec![
                TrackedDevicePose {
                    device_type: TrackedDeviceType::EyeView.as_i32(),
                    sub_index: 1,
                    is_valid: true,
                    timestamp_ns: 106_739_029_348_343,
                    position_m: Some(WireVec3f {
                        x: -0.031_45,
                        y: 0.0,
                        z: 0.0,
                    }),
                    orientation_xyzw: Some(WireQuatf {
                        qx: 0.0,
                        qy: 0.0,
                        qz: 0.0,
                        qw: 1.0,
                    }),
                    linear: None,
                    angular: None,
                    location_flags: 0,
                },
                TrackedDevicePose {
                    device_type: TrackedDeviceType::EyeView.as_i32(),
                    sub_index: 2,
                    is_valid: true,
                    timestamp_ns: 106_739_029_348_343,
                    position_m: Some(WireVec3f {
                        x: 0.031_45,
                        y: 0.0,
                        z: 0.0,
                    }),
                    orientation_xyzw: Some(WireQuatf {
                        qx: 0.0,
                        qy: 0.0,
                        qz: 0.0,
                        qw: 1.0,
                    }),
                    linear: None,
                    angular: None,
                    location_flags: 0,
                },
            ],
            event_timestamp_ns: 106_739_029_348_343,
        }),
        SessionControlEvent::UpdateLocalSpaceHeight(UpdateLocalSpaceHeightEvent {
            floor_height_meters: -1.52,
        }),
        SessionControlEvent::SyncManagerStats(sync_ev),
        SessionControlEvent::ControllerButton(ControllerButtonEvent { controller_id: 1 }),
    ];

    for ev in events {
        let payload = encode_session_control_event(&ev);
        assert_eq!(&payload[..2], &SESSION_CONTROL_NOTIFY_PREFIX);
        assert_eq!(decode_session_control_event(&payload).unwrap(), ev);
    }

    // 含 NaN 的 EyeTrackingDataEvent 验证解码字段不丢失且非 NaN 字段完整
    let eye_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::EyeTrackingData(Box::new(eye_ev)),
    )
    .unwrap();
    let mut rx = bytes::BytesMut::from(eye_mux.as_ref());
    let frame = try_decode_mux_frame(&mut rx).unwrap().unwrap();
    match decode_session_control_event(&frame.payload).unwrap() {
        SessionControlEvent::EyeTrackingData(decoded) => {
            assert!(decoded.eye_tracking_active);
            let dg = decoded.binocular_gaze_data.unwrap();
            assert!(dg.left_pupil_diameter_mm.is_nan());
            assert_eq!(dg.finite_right_pupil_diameter_mm(), Some(3.8));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 缺少 0x20 0xC9 前缀必须报错
    assert!(decode_session_control_event(&[0x00, 0x00, 0x12, 0x00]).is_err());
}

#[test]
fn forward_compat_unknown_wire_tags_are_skipped_without_dropping_known_fields() {
    // 构造 ControllerButtonEvent: 已知 tag 2 = 2 (varint)，再追加未知扩展字段：
    // - tag 10 (varint, wire type 0): key = (10<<3)|0 = 0x50, val = 0x2A
    // - tag 11 (fixed64, wire type 1): key = (11<<3)|1 = 0x59, 8 bytes
    // - tag 12 (length-delimited, wire type 2): key = (12<<3)|2 = 0x62, len=3, "abc"
    // - tag 13 (fixed32, wire type 5): key = (13<<3)|5 = 0x6D, 4 bytes (0.5f LE)
    let mut body = ControllerButtonEvent { controller_id: 2 }.encode_to_vec();
    body.extend_from_slice(&[0x50, 0x2A]);
    body.push(0x59);
    body.extend_from_slice(&123.456_f64.to_le_bytes());
    body.extend_from_slice(&[0x62, 0x03, b'a', b'b', b'c']);
    body.push(0x6D);
    body.extend_from_slice(&0.5_f32.to_le_bytes());

    let outer = EventMessage {
        event_type: "ControllerButtonEvent".to_owned(),
        contents: body,
    }
    .encode_to_vec();
    let mut payload = Vec::with_capacity(2 + outer.len());
    payload.extend_from_slice(&SESSION_CONTROL_NOTIFY_PREFIX);
    payload.extend_from_slice(&outer);

    let decoded = decode_session_control_event(&payload).unwrap();
    assert_eq!(
        decoded,
        SessionControlEvent::ControllerButton(ControllerButtonEvent { controller_id: 2 })
    );

    // 未知 0x20 0xC9 事件类型同样前向兼容不报错
    let unknown_outer = EventMessage {
        event_type: "FutureTrackingExtensionEvent".to_owned(),
        contents: vec![0x08, 0x01],
    }
    .encode_to_vec();
    let mut unknown_payload = vec![0x20, 0xC9];
    unknown_payload.extend_from_slice(&unknown_outer);
    let mux = encode_mux_frame_bytes(0x04, &unknown_payload).unwrap();
    let mut buf = bytes::BytesMut::from(mux.as_ref());
    let frame = try_decode_mux_frame(&mut buf).unwrap().unwrap();
    assert_eq!(
        decode_session_control_event(&frame.payload).unwrap(),
        SessionControlEvent::Unknown {
            event_type: "FutureTrackingExtensionEvent".to_owned(),
            raw_contents: vec![0x08, 0x01],
        }
    );
}

#[test]
fn audio_mic_volume_defaults_legacy_deserialization_clamping_and_autoratepanel_wire_json() {
    use pico_protocol::config::{
        DEFAULT_AUDIO_MIC_VOLUME_PCT, MAX_AUDIO_MIC_VOLUME_PCT, PeerConfigPatch,
        clamp_audio_mic_volume_pct, parse_peer_config_json,
    };

    // 1) 默认值 50 与重置联动
    let mut settings = StreamingSettings::default();
    assert_eq!(settings.audio_mic_volume_pct, DEFAULT_AUDIO_MIC_VOLUME_PCT);
    assert_eq!(settings.audio_mic_volume_pct, 50);
    assert!(settings.is_audio_default());
    assert_eq!(
        settings.set_audio_mic_volume_pct(180),
        MAX_AUDIO_MIC_VOLUME_PCT
    );
    assert_eq!(settings.audio_mic_volume_pct, 100);
    assert!(!settings.is_audio_default());
    settings.reset_audio_defaults();
    assert_eq!(settings.audio_mic_volume_pct, 50);
    assert!(settings.is_audio_default());

    // 2) 缺少 audio_mic_volume_pct 的旧配置 JSON 向后兼容反序列化为默认值 50
    let mut raw_val = serde_json::to_value(&settings).unwrap();
    raw_val
        .as_object_mut()
        .unwrap()
        .remove("audio_mic_volume_pct");
    let legacy: StreamingSettings = serde_json::from_value(raw_val.clone()).unwrap();
    assert_eq!(legacy.audio_mic_volume_pct, 50);
    legacy.validate().unwrap();

    // 3) 越界输入值在反序列化与钳制函数中被安全收束至 0..=100
    raw_val
        .as_object_mut()
        .unwrap()
        .insert("audio_mic_volume_pct".to_owned(), serde_json::json!(250));
    let clamped_high: StreamingSettings = serde_json::from_value(raw_val.clone()).unwrap();
    assert_eq!(clamped_high.audio_mic_volume_pct, 100);
    raw_val
        .as_object_mut()
        .unwrap()
        .insert("audio_mic_volume_pct".to_owned(), serde_json::json!(-12));
    let clamped_low: StreamingSettings = serde_json::from_value(raw_val).unwrap();
    assert_eq!(clamped_low.audio_mic_volume_pct, 0);
    assert_eq!(clamp_audio_mic_volume_pct(255), 100);

    // 手动构造越界值必须被 validate() 拦截
    let invalid = StreamingSettings {
        audio_mic_volume_pct: 120,
        ..StreamingSettings::default()
    };
    assert!(invalid.validate().is_err());

    // 4) 会话音频配置 JSON 与增量补丁精确写入 micVolume
    settings.set_audio_mic_volume_pct(78);
    let audio_cfg: serde_json::Value =
        serde_json::from_str(&encode_audio_session_config_json(&settings).unwrap()).unwrap();
    assert_eq!(audio_cfg["micVolume"], 78);

    let (patches, _) = parse_peer_config_json(r#"{"audio":{"micVolume":135}}"#).unwrap();
    assert_eq!(patches, vec![PeerConfigPatch::AudioMicVolumePct(100)]);
    settings.apply_peer_patches(&patches);
    assert_eq!(settings.audio_mic_volume_pct, 100);
    let inc: serde_json::Value = serde_json::from_str(
        &PeerConfigPatch::AudioMicVolumePct(140)
            .encode_incremental_wire_json()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(inc["audio"]["micVolume"], 100);

    // 5) autoRatePanel 激活态 JSON 精确字段名（active / qosRatio / targetKbps）
    let active_panel: serde_json::Value =
        serde_json::from_str(&encode_auto_rate_panel_json(true, 0.725, 43_500)).unwrap();
    assert_eq!(active_panel["autoRatePanel"]["active"], true);
    assert_eq!(active_panel["autoRatePanel"]["targetKbps"], 43_500);
    assert!((active_panel["autoRatePanel"]["qosRatio"].as_f64().unwrap() - 0.725).abs() < 1e-12);
}

#[test]
fn input_device_types_keycode_maps_and_cursor_styles_roundtrip() {
    use pico_protocol::input::{
        android_keycode_to_evdev, apple_carbon_to_evdev, evdev, evdev_mouse_button_to_pico,
        input_device_key_to_evdev, pico_mouse_button_to_evdev, windows_vk_to_evdev,
    };
    use pico_protocol::messages::{
        InputDeviceEvent, InputDeviceType, MOTION_ACTION_DOWN, MOTION_ACTION_SCROLL,
        MOTION_AXIS_VSCROLL, MOUSE_BTN_EXTRA, MOUSE_BTN_LEFT, MOUSE_BTN_MIDDLE, MOUSE_BTN_RIGHT,
        MOUSE_BTN_SIDE, MOUSE_MOVE_KEYCODE, MOUSE_WHEEL_KEYCODE, MouseCursorStyle,
        PCH_MOUSE_BTN_BACK, PCH_MOUSE_BTN_FORWARD, PCH_MOUSE_BTN_LEFT, PCH_MOUSE_BTN_MIDDLE,
        PCH_MOUSE_BTN_RIGHT, PchRequestEvent, XR_SHELL_SOURCE_CONTROLLER_BUTTON,
        XR_SHELL_SOURCE_DISPLAY_REGION,
    };

    // 1) All 6 InputDeviceType values round-trip cleanly
    for (raw, expected) in [
        (0, InputDeviceType::KeyboardReset),
        (1, InputDeviceType::Mouse),
        (2, InputDeviceType::KeyboardApple),
        (3, InputDeviceType::KeyboardWindows),
        (4, InputDeviceType::KeyboardUInput),
        (5, InputDeviceType::KeyboardAndroid),
    ] {
        assert_eq!(InputDeviceType::from_i32(raw), Some(expected));
        assert_eq!(expected.as_i32(), raw);
    }
    assert_eq!(InputDeviceType::from_i32(99), None);

    // 2) Exact 36B S09 MotionEvent wire length when axis fields are zero, plus scroll fields
    let hover_ev = MotionEvent {
        hmd_timestamp_ms: 106_388_861,
        display_id: "359063537".to_owned(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_HOVER_MOVE,
        norm_x: 0.5,
        norm_y: 0.25,
        axis_type: 0,
        axis_value: 0,
    };
    assert_eq!(hover_ev.encode_to_vec().len(), 36);
    let scroll_ev = MotionEvent {
        hmd_timestamp_ms: 106_388_900,
        display_id: "359063537".to_owned(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_SCROLL,
        norm_x: 0.5,
        norm_y: 0.5,
        axis_type: MOTION_AXIS_VSCROLL,
        axis_value: -120,
    };
    let decoded_scroll = MotionEvent::decode(scroll_ev.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded_scroll, scroll_ev);
    assert_eq!(MOTION_ACTION_DOWN, 0);

    // 3) XRShellInputButtonEvent S09 wire truth vectors:
    //    - entering display region: c8 0c 63 d8 0c 01 (source_type=99, active=true)
    //    - leaving display region:  c8 0c 63          (source_type=99, active=false)
    //    - controller button source: a8 06 b6 92 ef 4f c8 0c 02 d0 0c 94 4e
    let region_enter = XrShellInputButtonEvent {
        sample_time_ms: 0,
        source_type: XR_SHELL_SOURCE_DISPLAY_REGION,
        button_id: 0,
        active: true,
    };
    let region_leave = XrShellInputButtonEvent {
        sample_time_ms: 0,
        source_type: XR_SHELL_SOURCE_DISPLAY_REGION,
        button_id: 0,
        active: false,
    };
    let controller_src = XrShellInputButtonEvent {
        sample_time_ms: 167_495_990,
        source_type: XR_SHELL_SOURCE_CONTROLLER_BUTTON,
        button_id: 10_004,
        active: false,
    };
    assert_eq!(
        region_enter.encode_to_vec(),
        vec![0xc8, 0x0c, 0x63, 0xd8, 0x0c, 0x01]
    );
    assert_eq!(region_leave.encode_to_vec(), vec![0xc8, 0x0c, 0x63]);
    assert_eq!(
        controller_src.encode_to_vec(),
        vec![
            0xa8, 0x06, 0xb6, 0x92, 0xef, 0x4f, 0xc8, 0x0c, 0x02, 0xd0, 0x0c, 0x94, 0x4e
        ]
    );
    assert_eq!(
        XrShellInputButtonEvent::decode(region_enter.encode_to_vec().as_slice()).unwrap(),
        region_enter
    );
    assert_eq!(
        XrShellInputButtonEvent::decode(region_leave.encode_to_vec().as_slice()).unwrap(),
        region_leave
    );
    assert_eq!(
        XrShellInputButtonEvent::decode(controller_src.encode_to_vec().as_slice()).unwrap(),
        controller_src
    );

    // 3b) PCHRequestEvent exact wire encoding (tag 1: u64, tag 2: f32, tag 3: f32, tag 4: bool)
    let pch_enter = PchRequestEvent::enter(359_063_537, 1.0, 0.5);
    let pch_enter_raw = pch_enter.encode_to_vec();
    let mut expected_pch_enter = vec![0x08, 0xf1, 0xbf, 0x9b, 0xab, 0x01]; // tag 1 varint 359063537
    expected_pch_enter.push(0x15); // tag 2 fixed32
    expected_pch_enter.extend_from_slice(&1.0_f32.to_le_bytes());
    expected_pch_enter.push(0x1d); // tag 3 fixed32
    expected_pch_enter.extend_from_slice(&0.5_f32.to_le_bytes());
    expected_pch_enter.extend_from_slice(&[0x20, 0x01]); // tag 4 bool true
    assert_eq!(pch_enter_raw, expected_pch_enter);
    assert_eq!(
        PchRequestEvent::decode(pch_enter_raw.as_slice()).unwrap(),
        pch_enter
    );
    let pch_cancel = PchRequestEvent::cancel();
    assert!(pch_cancel.encode_to_vec().is_empty());
    assert_eq!(PchRequestEvent::decode(&[][..]).unwrap(), pch_cancel);

    // 4) Bidirectional InputDeviceEvent constructors preserve exact wire semantics
    assert_eq!(
        InputDeviceEvent::keyboard_reset().encode_to_vec(),
        vec![0x22, 0x00, 0x2a, 0x00]
    );
    let uinput_a = InputDeviceEvent::keyboard_uinput(evdev::KEY_A, true);
    assert_eq!(
        uinput_a.device_type_enum(),
        Some(InputDeviceType::KeyboardUInput)
    );
    assert_eq!(
        InputDeviceEvent::decode(uinput_a.encode_to_vec().as_slice()).unwrap(),
        uinput_a
    );
    let move_ev = InputDeviceEvent::mouse_move_relative(4.0, -2.0);
    assert_eq!(move_ev.keycode, MOUSE_MOVE_KEYCODE);
    assert_eq!(
        InputDeviceEvent::decode(move_ev.encode_to_vec().as_slice()).unwrap(),
        move_ev
    );
    let scroll_in = InputDeviceEvent::mouse_scroll(10.0, -120.0);
    assert_eq!(scroll_in.keycode, MOUSE_WHEEL_KEYCODE);
    assert_eq!(
        InputDeviceEvent::decode(scroll_in.encode_to_vec().as_slice()).unwrap(),
        scroll_in
    );
    // HMD -> PC left button (keycode = 1): 08 01 10 01 18 01
    let hmd_left_btn = InputDeviceEvent::mouse_button(MOUSE_BTN_LEFT, true);
    assert_eq!(
        hmd_left_btn.encode_to_vec(),
        vec![0x08, 0x01, 0x10, 0x01, 0x18, 0x01]
    );
    // PC -> HMD left button (keycode = 0 omitted in proto3): press 08 01 18 01, release 08 01
    let pch_left_down = InputDeviceEvent::mouse_button_evdev(evdev::BTN_LEFT, true).unwrap();
    assert_eq!(pch_left_down.keycode, PCH_MOUSE_BTN_LEFT);
    assert_eq!(pch_left_down.encode_to_vec(), vec![0x08, 0x01, 0x18, 0x01]);
    assert_eq!(
        InputDeviceEvent::decode(pch_left_down.encode_to_vec().as_slice()).unwrap(),
        pch_left_down
    );
    let pch_left_up = InputDeviceEvent::mouse_button_evdev(evdev::BTN_LEFT, false).unwrap();
    assert_eq!(pch_left_up.keycode, PCH_MOUSE_BTN_LEFT);
    assert_eq!(pch_left_up.encode_to_vec(), vec![0x08, 0x01]);
    assert_eq!(
        InputDeviceEvent::decode(pch_left_up.encode_to_vec().as_slice()).unwrap(),
        pch_left_up
    );

    // 5) Asymmetric mouse button maps: HMD -> PC (Android bitmask 1/2/4/8/16) vs PC -> HMD (0..=4: 3=Forward, 4=Back)
    assert_eq!(pico_mouse_button_to_evdev(0), None);
    assert_eq!(pico_mouse_button_to_evdev(3), None);
    assert_eq!(
        pico_mouse_button_to_evdev(MOUSE_BTN_LEFT),
        Some(evdev::BTN_LEFT)
    );
    assert_eq!(
        pico_mouse_button_to_evdev(MOUSE_BTN_RIGHT),
        Some(evdev::BTN_RIGHT)
    );
    assert_eq!(
        pico_mouse_button_to_evdev(MOUSE_BTN_MIDDLE),
        Some(evdev::BTN_MIDDLE)
    );
    assert_eq!(
        pico_mouse_button_to_evdev(MOUSE_BTN_SIDE),
        Some(evdev::BTN_SIDE)
    );
    assert_eq!(
        pico_mouse_button_to_evdev(MOUSE_BTN_EXTRA),
        Some(evdev::BTN_EXTRA)
    );
    assert_eq!(pico_mouse_button_to_evdev(MOUSE_MOVE_KEYCODE), None);
    assert_eq!(pico_mouse_button_to_evdev(MOUSE_WHEEL_KEYCODE), None);
    assert_eq!(
        evdev_mouse_button_to_pico(evdev::BTN_LEFT),
        Some(PCH_MOUSE_BTN_LEFT)
    );
    assert_eq!(
        evdev_mouse_button_to_pico(evdev::BTN_RIGHT),
        Some(PCH_MOUSE_BTN_RIGHT)
    );
    assert_eq!(
        evdev_mouse_button_to_pico(evdev::BTN_MIDDLE),
        Some(PCH_MOUSE_BTN_MIDDLE)
    );
    assert_eq!(
        evdev_mouse_button_to_pico(evdev::BTN_EXTRA),
        Some(PCH_MOUSE_BTN_FORWARD)
    );
    assert_eq!(
        evdev_mouse_button_to_pico(evdev::BTN_FORWARD),
        Some(PCH_MOUSE_BTN_FORWARD)
    );
    assert_eq!(
        evdev_mouse_button_to_pico(evdev::BTN_SIDE),
        Some(PCH_MOUSE_BTN_BACK)
    );
    assert_eq!(
        evdev_mouse_button_to_pico(evdev::BTN_BACK),
        Some(PCH_MOUSE_BTN_BACK)
    );

    // 6) Stateless keyboard keycode mapping across all 4 source schemes -> Linux evdev
    assert_eq!(
        input_device_key_to_evdev(InputDeviceType::KeyboardUInput, i32::from(evdev::KEY_K)),
        Some(evdev::KEY_K)
    );
    assert_eq!(
        input_device_key_to_evdev(InputDeviceType::KeyboardUInput, 0),
        None
    );
    assert_eq!(windows_vk_to_evdev(0x41), Some(evdev::KEY_A));
    assert_eq!(windows_vk_to_evdev(0x5A), Some(evdev::KEY_Z));
    assert_eq!(windows_vk_to_evdev(0x0D), Some(evdev::KEY_ENTER));
    assert_eq!(windows_vk_to_evdev(0xA0), Some(evdev::KEY_LEFTSHIFT));
    assert_eq!(windows_vk_to_evdev(0xA3), Some(evdev::KEY_RIGHTCTRL));
    assert_eq!(windows_vk_to_evdev(0x7B), Some(evdev::KEY_F12));
    assert_eq!(apple_carbon_to_evdev(0x00), Some(evdev::KEY_A));
    assert_eq!(apple_carbon_to_evdev(0x24), Some(evdev::KEY_ENTER));
    assert_eq!(apple_carbon_to_evdev(0x35), Some(evdev::KEY_ESC));
    assert_eq!(apple_carbon_to_evdev(0x37), Some(evdev::KEY_LEFTMETA));
    assert_eq!(apple_carbon_to_evdev(0x7B), Some(evdev::KEY_LEFT));
    assert_eq!(android_keycode_to_evdev(29), Some(evdev::KEY_A));
    assert_eq!(android_keycode_to_evdev(54), Some(evdev::KEY_Z));
    assert_eq!(android_keycode_to_evdev(66), Some(evdev::KEY_ENTER));
    assert_eq!(android_keycode_to_evdev(67), Some(evdev::KEY_BACKSPACE));
    assert_eq!(android_keycode_to_evdev(111), Some(evdev::KEY_ESC));
    assert_eq!(android_keycode_to_evdev(113), Some(evdev::KEY_LEFTCTRL));
    assert_eq!(android_keycode_to_evdev(131), Some(evdev::KEY_F1));
    assert_eq!(
        input_device_key_to_evdev(InputDeviceType::KeyboardWindows, 0x4B),
        Some(evdev::KEY_K)
    );
    assert_eq!(
        input_device_key_to_evdev(InputDeviceType::KeyboardApple, 0x28),
        Some(evdev::KEY_K)
    );
    assert_eq!(
        input_device_key_to_evdev(InputDeviceType::KeyboardAndroid, 39),
        Some(evdev::KEY_K)
    );
    assert_eq!(input_device_key_to_evdev(InputDeviceType::Mouse, 1), None);

    // 7) MouseCursorStyleEvent 0..=11 exact wire encoding (0 => 0 bytes, 1..=11 => [0x08, v])
    for style in MouseCursorStyle::ALL {
        let ev = MouseCursorStyleEvent::from_style(style);
        assert_eq!(ev.style(), Some(style));
        let encoded = ev.encode_to_vec();
        if style == MouseCursorStyle::Unknown {
            assert!(encoded.is_empty());
        } else {
            assert_eq!(encoded, vec![0x08, style.as_i32() as u8]);
        }
        let decoded = MouseCursorStyleEvent::decode(encoded.as_slice()).unwrap();
        assert_eq!(decoded.style(), Some(style));
    }
    assert_eq!(MouseCursorStyle::from_i32(12), None);

    // 8) Legacy StreamingSettings JSON containing removed non-native fields deserializes cleanly
    //    and re-serialization MUST NOT emit those removed keys.
    let mut val = serde_json::to_value(StreamingSettings::default()).unwrap();
    val.as_object_mut().unwrap().insert(
        "desktop_remote_input".to_owned(),
        serde_json::Value::Bool(false),
    );
    val.as_object_mut().unwrap().insert(
        "host_input_capture_enabled".to_owned(),
        serde_json::Value::Bool(false),
    );
    val.as_object_mut().unwrap().insert(
        "host_input_trigger_edge".to_owned(),
        serde_json::Value::String("manual_only".to_owned()),
    );
    let parsed: StreamingSettings = serde_json::from_value(val).unwrap();
    assert_eq!(parsed, StreamingSettings::default());
    let reserialized = serde_json::to_string(&parsed).unwrap();
    assert!(!reserialized.contains("desktop_remote_input"));
    assert!(!reserialized.contains("host_input_capture_enabled"));
    assert!(!reserialized.contains("host_input_trigger_edge"));
}

#[test]
fn stage_b_pch_input_scroll_buttons_and_native_wire_config() {
    use pico_protocol::config::{
        HostConnectPolicy, encode_connect_policy_change_json, encode_full_wire_config,
    };
    use pico_protocol::input::{
        PCH_MOUSE_BTN_BACK, PCH_MOUSE_BTN_FORWARD, PCH_MOUSE_BTN_LEFT, PCH_MOUSE_BTN_MIDDLE,
        PCH_MOUSE_BTN_RIGHT, evdev,
    };
    use pico_protocol::messages::{InputDeviceEvent, PchRequestEvent};

    // 1) PC -> HMD (0-based) evdev mouse button mapping including BTN_BACK (4) / BTN_FORWARD (3)
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_LEFT, true),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_LEFT, true))
    );
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_RIGHT, false),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_RIGHT, false))
    );
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_MIDDLE, true),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_MIDDLE, true))
    );
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_SIDE, true),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_BACK, true))
    );
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_BACK, true),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_BACK, true))
    );
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_EXTRA, false),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_FORWARD, false))
    );
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_FORWARD, false),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_FORWARD, false))
    );
    assert_eq!(InputDeviceEvent::mouse_button_evdev(0xFFFF, true), None);

    // 2) Scroll 13B exact Stage 1 wire match
    let scroll_v = InputDeviceEvent::mouse_scroll(0.0, 100.0);
    assert_eq!(scroll_v.encode_to_vec().len(), 13);

    // 3) PchRequestEvent::exit / enter enforce non-zero cursor_screen_object_id and clamped coords
    let exit_ev = PchRequestEvent::exit(359_063_537, 0.25, 0.75);
    assert_eq!(exit_ev.cursor_screen_object_id, 359_063_537);
    assert!(!exit_ev.active);
    assert!((exit_ev.mouse_position_x - 0.25).abs() < 1e-6);
    assert!((exit_ev.mouse_position_y - 0.75).abs() < 1e-6);
    let exit_decoded = PchRequestEvent::decode(exit_ev.encode_to_vec().as_slice()).unwrap();
    assert_eq!(exit_decoded, exit_ev);

    let exit_zero_guard = PchRequestEvent::exit(0, -0.5, 1.5);
    assert_eq!(exit_zero_guard.cursor_screen_object_id, 1);
    assert!(!exit_zero_guard.active);
    assert_eq!(exit_zero_guard.mouse_position_x, 0.0);
    assert_eq!(exit_zero_guard.mouse_position_y, 1.0);

    let enter_zero_guard = PchRequestEvent::enter(0, f32::NAN, f32::INFINITY);
    assert_eq!(enter_zero_guard.cursor_screen_object_id, 1);
    assert!(enter_zero_guard.active);
    assert_eq!(enter_zero_guard.mouse_position_x, 0.5);
    assert_eq!(enter_zero_guard.mouse_position_y, 0.5);

    // 4) Native wire JSON contains connect.autoKmReverseControl and zero removed custom keys
    let settings = StreamingSettings::default();
    let policy = HostConnectPolicy {
        auto_km_reverse_control: true,
        ..HostConnectPolicy::default()
    };
    let wire_json = encode_full_wire_config(&settings, &policy, &[]).unwrap();
    assert!(!wire_json.contains("desktop_remote_input"));
    assert!(!wire_json.contains("host_input_capture_enabled"));
    assert!(!wire_json.contains("host_input_trigger_edge"));
    assert!(!wire_json.contains("hostInputCapture"));
    assert!(wire_json.contains("\"autoKmReverseControl\":true"));

    let connect_change = encode_connect_policy_change_json(&policy).unwrap();
    let parsed_change: serde_json::Value = serde_json::from_str(&connect_change).unwrap();
    assert_eq!(
        parsed_change["connect"]["autoKmReverseControl"],
        serde_json::Value::Bool(true)
    );
}

#[test]
fn video_codec_param_10bit_tag8_and_official_preset_aliases_roundtrip() {
    use pico_protocol::config::VrResolutionPreset;
    use pico_protocol::messages::VideoBitDepthKind;

    let param_10bit = VideoCodecParam {
        codec: VideoCodecKind::Hevc.as_i32(),
        coded_width: 1152,
        coded_height: 1152,
        bitrate_kbps: 76_800,
        frame_rate: 90,
        slice_enabled: false,
        gop: 0,
        bit_depth: VideoBitDepthKind::Bit10.as_i32(),
    };
    let raw = param_10bit.encode_to_vec();
    // tag 8 varint = 0x40, value 1 = 0x01
    assert_eq!(&raw[raw.len() - 2..], &[0x40, 0x01]);
    let decoded = VideoCodecParam::decode(raw.as_slice()).unwrap();
    assert_eq!(decoded, param_10bit);
    assert_eq!(
        VideoBitDepthKind::from_i32(decoded.bit_depth),
        Some(VideoBitDepthKind::Bit10)
    );

    assert_eq!(VideoCodecKind::from_i32(3), Some(VideoCodecKind::Av1));
    assert_eq!(
        serde_json::from_str::<VrResolutionPreset>("\"uhdplus\"").unwrap(),
        VrResolutionPreset::UltraPlus
    );
    assert_eq!(
        serde_json::from_str::<VrResolutionPreset>("\"legendplus\"").unwrap(),
        VrResolutionPreset::LegendPlus
    );
    assert_eq!(VrResolutionPreset::UltraPlus.official_wire_key(), "uhdplus");
    assert_eq!(
        VrResolutionPreset::LegendPlus.official_wire_key(),
        "legendplus"
    );
    let actual_table: Vec<(&'static str, u32)> = VrResolutionPreset::ALL
        .into_iter()
        .map(|p| (p.official_wire_key(), p.eye_pixels()))
        .collect();
    assert_eq!(
        actual_table,
        vec![
            ("smooth", 1728),
            ("sd", 1920),
            ("hd", 2208),
            ("ultra", 2592),
            ("uhd", 3120),
            ("uhdplus", 3480),
            ("legend", 4320),
            ("legendplus", 5184),
        ]
    );
}
