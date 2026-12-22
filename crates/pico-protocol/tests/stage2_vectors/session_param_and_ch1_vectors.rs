use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event, encode_ch1_event};
use pico_protocol::messages::{
    AudioCodecParam, AudioTrack, ChangeBodyTrackingStateEvent, ChangeDisplayStreamingParamRequest,
    ChangeDisplayStreamingParamResponse, ChangeFaceTrackingStateEvent,
    ChangeHandTrackingStateEvent, ConnectionType, ControlTrack, DEFAULT_SESSION_NAME,
    DEFAULT_STREAM_FRAMING_MODE, DEFAULT_UDP_PROBE_MODE, DisplayResolution, DisplayStreamStat,
    DisplayStreamingParam, LaunchSteamVrRequest, LaunchSteamVrResponse, MOTION_ACTION_HOVER_MOVE,
    MotionEvent, MouseCursorStyleEvent, RpcResult, SessionActionType, SessionParam,
    SetStreamingSessionParamRequest, SetStreamingSessionParamResponse,
    StartDisplayStreamingRequest, StartSteamVrStreamingRequest, StartSteamVrStreamingResponse,
    SteamVrState, StopDisplayStreamingRequest, StopDisplayStreamingResponse,
    StopSteamVrStreamingRequest, StopSteamVrStreamingResponse, StreamFramingParam,
    StreamingDebugOptionsEvent, TrackDirection, TransportParam, UdpProbeParam,
    UpdateDesktopStreamingStatisticsEvent, UpdateSteamVrAppEvent, UpdateSteamVrStateEvent,
    VR_EYE_TRACK_LEFT, VR_EYE_TRACK_RIGHT, VideoCodecKind, VideoCodecParam, VideoTrack,
    XrShellInputButtonEvent,
};
use prost::Message;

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
        AuthCh1Event::StopSteamVrStreamingRequest(StopSteamVrStreamingRequest {
            request_id: "12345678".to_owned(),
        }),
        AuthCh1Event::StopSteamVrStreamingResponse(StopSteamVrStreamingResponse {
            request_id: "12345678".to_owned(),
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

    // 实机抓包/日志校验：头显退出 VR 发的 8 字符 request_id StopSteamVRStreamingRequest 外层 EventMessage 精确 42 字节
    let stop_vr_env = Ch1EventEnvelope::Auth(AuthCh1Event::StopSteamVrStreamingRequest(
        StopSteamVrStreamingRequest {
            request_id: "sQwcu2qR".to_owned(),
        },
    ));
    let stop_vr_raw = encode_ch1_event(&stop_vr_env);
    assert_eq!(stop_vr_raw.len(), 42);
    assert_eq!(decode_ch1_event(&stop_vr_raw).unwrap(), stop_vr_env);
}
