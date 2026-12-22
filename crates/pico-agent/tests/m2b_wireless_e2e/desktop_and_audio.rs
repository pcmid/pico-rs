use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::bitstream_and_openxr_helpers::*;
use crate::bitstream_verifier::LocalBitstreamVerifierSink;
use crate::harness::*;
use pico_agent::audio::AUDIO_PCM_10MS_BYTES;
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::runtime::{RuntimeControlCommand, start_agent_runtime};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event};
use pico_protocol::frame::{CHANNEL_DEFAULT_PICO_CONNECT, encode_mux_frame_bytes};
use pico_protocol::media::{
    ANNEX_B_START_CODE_4, VIDEO_FRAME_HEADER_LEN, align_hevc_height_64,
    encode_idr_request_mux_frame, split_video_frame_payload,
};
use pico_protocol::messages::{
    ChangeConfigEvent, ConnectionType, ControlTrack, DEFAULT_SESSION_NAME, DisplayResolution,
    DisplayStreamingParam, LaunchSteamVrRequest, SessionActionType, SessionParam,
    SetDisplayResolutionRequest, SetStreamingSessionParamResponse, StartDisplayStreamingRequest,
    StartSteamVrStreamingRequest, StopDisplayStreamingRequest, TrackDirection, TransportParam,
    VideoTrack,
};
use tokio::sync::oneshot;

// =============================================================================
// 测试 1：真实 GPU 无线桌面出画、64px 高度对齐、无损切分辨率、0xbd 0x01 按需 IDR 与 ffprobe/ffmpeg 实解
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_real_gpu_wireless_desktop_streaming_resize_idr_and_ffprobe_e2e() {
    let _gpu_guard = M2B_GPU_LOCK.lock().await;
    let probe_ctx = match VulkanGpuContext::new_default() {
        Ok(ctx) => ctx,
        Err(err) => {
            eprintln!("[skip] 无可用 Vulkan GPU: {err}");
            return;
        }
    };
    if !probe_ctx.supports_vulkan_video_h265() || !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 当前环境缺少 Vulkan Video HEVC 编码或 ffmpeg");
        return;
    }
    drop(probe_ctx);

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = build_isolated_agent_config(&tmp, "desktop");
    cfg.desktop_frame_provider_factory = Some(Arc::new(|_ctx, w, h| {
        Ok(Box::new(SyntheticDesktopProvider {
            width: w,
            height: h,
            frame_seq: 0,
        }))
    }));
    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;

    // 1) 请求桌面起流 1280x720@60 -> HEVC 64px 高度对齐应协商为 1280x768
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "desk-001".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "359063537".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 1280.0,
                    height: 720.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 16_000,
                reason: None,
                capture_resolution: Some(DisplayResolution {
                    width: 1280.0,
                    height: 720.0,
                    scale: 1.0,
                }),
            }],
        }),
    ))
    .await;

    let session_req = match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => *r,
        other => panic!("期望 SetStreamingSessionParamRequest, 实际: {other:?}"),
    };
    assert_eq!(session_req.action_type, SessionActionType::Desktop.as_i32());
    assert!(!session_req.config_json.is_empty());
    assert!(!session_req.audio_config_json.is_empty());
    let sp = session_req.session_param.as_ref().unwrap();
    assert_eq!(sp.video_tracks.len(), 1);
    let vt = &sp.video_tracks[0];
    assert_eq!(vt.src_width, 1280);
    assert_eq!(vt.src_height, 720);
    assert_eq!(vt.display_width, 1280);
    assert_eq!(vt.display_height, 720);
    let vc = vt.codec_param.as_ref().unwrap();
    assert_eq!(vc.coded_width, 1280);
    assert_eq!(vc.coded_height, align_hevc_height_64(720));
    assert_eq!(vc.coded_height, 768);
    let pc_udp_probe = sp.udp_probe.as_ref().unwrap();
    assert!(pc_udp_probe.port > 0);

    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(r)) => {
            assert_eq!(r.result.unwrap().result_code, 0);
            assert_eq!(
                r.streaming_params[0]
                    .capture_resolution
                    .as_ref()
                    .unwrap()
                    .scale,
                0.0
            );
        }
        other => panic!("期望 StartDisplayStreamingResponse, 实际: {other:?}"),
    }

    // 2) 头显回复 SetStreamingSessionParamResponse（绑定视频下行 ch=5、控制 ch=6）
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: session_req.request_id.clone(),
                action_type: SessionActionType::Desktop.as_i32(),
                session_param: Some(SessionParam {
                    session_id: sp.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: Vec::new(),
                    video_tracks: vec![VideoTrack {
                        track_id: vt.track_id.clone(),
                        display_or_eye_name: "359063537".to_owned(),
                        codec_param: vt.codec_param.clone(),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 5,
                        }),
                        framing: vt.framing.clone(),
                        src_width: 1280,
                        src_height: 720,
                        display_width: 1280,
                        display_height: 720,
                    }],
                    control_track: Some(ControlTrack {
                        track_id: sp.control_track.as_ref().unwrap().track_id.clone(),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Duplex.as_i32(),
                            channel_id: 6,
                        }),
                    }),
                    udp_probe: None,
                }),
            },
        )),
    ))
    .await;

    // 3) 接收前 4 帧（0=IDR, 1..3=P 帧）后发 0xbd 0x01 按需 IDR
    let mut seg1_hevc = Vec::<u8>::new();
    let mut seg1_frames = 0usize;
    let mut last_fidx_before_idr = 0u32;
    let mut idr_requested = false;
    let mut saw_on_demand_idr = false;

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !saw_on_demand_idr {
        let f = hmd.recv_mux().await;
        if f.channel != 0x05 {
            continue;
        }
        assert!(f.payload.len() > VIDEO_FRAME_HEADER_LEN);
        let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
        assert_eq!(hdr.pose_quat_xyzw, [0.0; 4]);
        assert_eq!(hdr.pose_pos_xyz, [0.0; 3]);
        assert_eq!(hdr.foveation_uv, [0.0; 2]);
        assert_eq!(hdr.render_duration_ms, 0);
        assert!(hdr.timestamp_ns > 0);
        assert_eq!(&bs[0..4], &ANNEX_B_START_CODE_4);

        let is_idr = contains_hevc_idr_nal(bs);
        if seg1_frames == 0 {
            assert_eq!(hdr.frame_index, 0);
            assert!(is_idr, "桌面首帧必须为 HEVC IDR 关键帧");
        } else if !idr_requested {
            assert_eq!(hdr.frame_index, seg1_frames as u32);
            assert!(!is_idr, "无限 GOP 稳态期间不应自发插入周期 IDR");
        } else if is_idr {
            // S09 实证：0xbd 0x01 按需 IDR 绝对不归零 frame_index！
            assert!(
                hdr.frame_index > last_fidx_before_idr,
                "按需 IDR 不得归零 frame_index: got={}, prev={last_fidx_before_idr}",
                hdr.frame_index
            );
            saw_on_demand_idr = true;
        }

        seg1_hevc.extend_from_slice(bs);
        seg1_frames += 1;

        if seg1_frames == 4 && !idr_requested {
            last_fidx_before_idr = hdr.frame_index;
            idr_requested = true;
            let idr_mux = encode_idr_request_mux_frame(0x05).unwrap();
            hmd.send_raw(&idr_mux).await;
        }
    }
    assert!(
        saw_on_demand_idr,
        "发出 0xbd 0x01 后必须收到按需 IDR 关键帧"
    );

    let seg1_rgb = verify_bitstream_with_ffprobe_and_ffmpeg(
        &seg1_hevc,
        "hevc",
        "hevc",
        1280,
        768,
        seg1_frames,
    );
    assert_quadrant_and_bottom_padding(&seg1_rgb, 1280, 768, 720, "desktop-1280x720->768");

    // 4) 发送 SetDisplayResolutionRequest 切至 640x360 -> 对齐编码为 640x384 且 frame_index 归零重发 IDR
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "resize-001".to_owned(),
            display_id: "359063537".to_owned(),
            resolution: Some(DisplayResolution {
                width: 640.0,
                height: 360.0,
                scale: 1.0,
            }),
        }),
    ))
    .await;

    let mut seg2_hevc = Vec::<u8>::new();
    let mut seg2_frames = 0usize;
    let mut started_seg2 = false;
    let mut got_resize_resp = false;
    let resize_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < resize_deadline && !(got_resize_resp && seg2_frames >= 3) {
        let f = hmd.recv_mux().await;
        if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            if let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(r))) =
                decode_ch1_event(&f.payload)
            {
                assert_eq!(r.result.unwrap().result_code, 0);
                got_resize_resp = true;
            }
            continue;
        }
        if f.channel != 0x05 {
            continue;
        }
        let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
        if !started_seg2 {
            if hdr.frame_index == 0 && contains_hevc_idr_nal(bs) {
                started_seg2 = true;
                seg2_hevc.extend_from_slice(bs);
                seg2_frames = 1;
            }
        } else {
            assert_eq!(hdr.frame_index, seg2_frames as u32);
            seg2_hevc.extend_from_slice(bs);
            seg2_frames += 1;
        }
    }
    assert!(got_resize_resp, "应收到 SetDisplayResolutionResponse");
    assert!(
        started_seg2 && seg2_frames >= 3,
        "切分辨率后应收到 frame_index=0 新分辨率 HEVC 流"
    );
    let seg2_rgb =
        verify_bitstream_with_ffprobe_and_ffmpeg(&seg2_hevc, "hevc", "hevc", 640, 384, seg2_frames);
    assert_quadrant_and_bottom_padding(&seg2_rgb, 640, 384, 360, "desktop-640x360->384");

    // 5) 停流校验过渡态 SetStreamingSessionParamRequest(action_type=0)
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StopDisplayStreamingRequest(StopDisplayStreamingRequest {
            request_id: "stop-001".to_owned(),
            reason_or_flag: 1,
            display_id: "359063537".to_owned(),
        }),
    ))
    .await;
    let mut got_transition = false;
    let mut got_stop_resp = false;
    while !(got_transition && got_stop_resp) {
        match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
                assert_eq!(r.action_type, SessionActionType::Transition.as_i32());
                assert!(r.session_param.unwrap().video_tracks.is_empty());
                got_transition = true;
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::StopDisplayStreamingResponse(r)) => {
                assert_eq!(r.result.unwrap().result_code, 0);
                got_stop_resp = true;
            }
            _ => {}
        }
    }

    agent.shutdown().await;
}

// =============================================================================
// 测试 4 [P0 回归]：头显麦克风上行通道 (AudioTrack[1] Recv, 默认 Ch 0x03) 绝不写入宿主机扬声器播放后端
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_p0_headset_mic_inbound_never_plays_on_host_speaker_in_desktop_and_vr() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = build_isolated_agent_config(&tmp, "p0-mic-isolation");
    let virtual_mic_pushes = Arc::new(AtomicUsize::new(0));
    cfg.audio_backend = Some(Box::new(CountingAudioBackend {
        virtual_mic_pushes: Arc::clone(&virtual_mic_pushes),
    }));
    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;

    let query_audio_stats = |tx: &tokio::sync::mpsc::Sender<RuntimeControlCommand>| {
        let tx = tx.clone();
        async move {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(RuntimeControlCommand::QueryAudioBridgeStats(reply_tx))
                .await
                .unwrap();
            reply_rx.await.unwrap()
        }
    };

    let pcm_10ms = vec![0x3Au8; AUDIO_PCM_10MS_BYTES];

    // 1) 阶段 2 桌面起流：核验 AudioTrack[0]=Send ch=2, AudioTrack[1]=Recv ch=3
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "p0-desk-1".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "359063537".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 1280.0,
                    height: 720.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 16_000,
                reason: None,
                capture_resolution: None,
            }],
        }),
    ))
    .await;

    let desk_session_req = match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => *r,
        other => panic!("期望 SetStreamingSessionParamRequest, 实际: {other:?}"),
    };
    let _ = hmd.recv_next_ch1().await; // StartDisplayStreamingResponse
    let desk_sp = desk_session_req.session_param.as_ref().unwrap();
    assert_eq!(desk_sp.audio_tracks.len(), 2);
    assert_eq!(
        desk_sp.audio_tracks[0]
            .transport
            .as_ref()
            .unwrap()
            .channel_id,
        2
    );
    let mic_recv_ch = desk_sp.audio_tracks[1]
        .transport
        .as_ref()
        .unwrap()
        .channel_id as u8;
    assert_eq!(mic_recv_ch, 3);

    // 1a) Desktop + AudioOutputMode::Both + audio_mic_enabled = true
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: r#"{"audio":{"output":"both","mic":true}}"#.to_owned(),
        },
    )))
    .await;
    hmd.send_raw(&encode_mux_frame_bytes(mic_recv_ch, &pcm_10ms).unwrap())
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if query_audio_stats(&agent.control_tx)
                .await
                .headset_mic_allowed_frames
                >= 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Desktop + Both + mic=true 下应计入 headset_mic_allowed_frames");
    let st = query_audio_stats(&agent.control_tx).await;
    assert_eq!(virtual_mic_pushes.load(Ordering::Acquire), 1);
    assert_eq!(st.headset_mic_allowed_frames, 1);
    assert_eq!(st.headset_mic_buffered_bytes, AUDIO_PCM_10MS_BYTES);

    // 1b) Desktop + AudioOutputMode::Both + audio_mic_enabled = false
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: r#"{"audio":{"output":"both","mic":false}}"#.to_owned(),
        },
    )))
    .await;
    hmd.send_raw(&encode_mux_frame_bytes(mic_recv_ch, &pcm_10ms).unwrap())
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if query_audio_stats(&agent.control_tx)
                .await
                .headset_mic_blocked_policy
                >= 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Desktop + Both + mic=false 下应拦截计入 headset_mic_blocked_policy");
    let st = query_audio_stats(&agent.control_tx).await;
    assert_eq!(virtual_mic_pushes.load(Ordering::Acquire), 1);
    assert_eq!(st.headset_mic_allowed_frames, 1);
    assert_eq!(st.headset_mic_blocked_policy, 1);
    assert_eq!(st.headset_mic_buffered_bytes, 0);

    // 1c) Desktop + AudioOutputMode::Pc + audio_mic_enabled = true（含未对齐 3 字节坏帧校验）
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: r#"{"audio":{"output":"pc","mic":true}}"#.to_owned(),
        },
    )))
    .await;
    hmd.send_raw(&encode_mux_frame_bytes(mic_recv_ch, &pcm_10ms).unwrap())
        .await;
    hmd.send_raw(&encode_mux_frame_bytes(mic_recv_ch, &[1u8, 2, 3]).unwrap())
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let s = query_audio_stats(&agent.control_tx).await;
            if s.headset_mic_allowed_frames >= 2 && s.headset_mic_invalid_frames >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Desktop + Pc + mic=true 下应消费合法帧并拒收未对齐帧");
    assert_eq!(virtual_mic_pushes.load(Ordering::Acquire), 2);

    // 2) 阶段 2 VR 双目起流：核验 AudioTrack[1] 在 Pc / Both 与 mic = true / false 下均仅路由至虚拟麦克风
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::LaunchSteamVrRequest(
        LaunchSteamVrRequest {
            request_id: "p0-vr-launch-1".to_owned(),
        },
    )))
    .await;
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "p0-vr-1".to_owned(),
        }),
    ))
    .await;
    let vr_req = loop {
        if let Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) =
            hmd.recv_next_ch1().await
            && r.action_type == SessionActionType::SteamVr.as_i32()
        {
            break *r;
        }
    };
    let vr_mic_ch = vr_req.session_param.as_ref().unwrap().audio_tracks[1]
        .transport
        .as_ref()
        .unwrap()
        .channel_id as u8;
    assert_eq!(vr_mic_ch, 3);

    // 2a) VR + Pc + mic=true
    hmd.send_raw(&encode_mux_frame_bytes(vr_mic_ch, &pcm_10ms).unwrap())
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if query_audio_stats(&agent.control_tx)
                .await
                .headset_mic_allowed_frames
                >= 3
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("VR + Pc + mic=true 应计入 headset_mic_allowed_frames");
    assert_eq!(virtual_mic_pushes.load(Ordering::Acquire), 3);

    // 2b) VR + Pc + mic=false
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: r#"{"audio":{"output":"pc","mic":false}}"#.to_owned(),
        },
    )))
    .await;
    hmd.send_raw(&encode_mux_frame_bytes(vr_mic_ch, &pcm_10ms).unwrap())
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if query_audio_stats(&agent.control_tx)
                .await
                .headset_mic_blocked_policy
                >= 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("VR + Pc + mic=false 应计入 headset_mic_blocked_policy");
    assert_eq!(virtual_mic_pushes.load(Ordering::Acquire), 3);

    // 2c) VR + Both + mic=true
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: r#"{"audio":{"output":"both","mic":true}}"#.to_owned(),
        },
    )))
    .await;
    hmd.send_raw(&encode_mux_frame_bytes(vr_mic_ch, &pcm_10ms).unwrap())
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if query_audio_stats(&agent.control_tx)
                .await
                .headset_mic_allowed_frames
                >= 4
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("VR + Both + mic=true 应计入 headset_mic_allowed_frames");

    let final_stats = query_audio_stats(&agent.control_tx).await;
    assert_eq!(
        virtual_mic_pushes.load(Ordering::Acquire),
        4,
        "头显麦克风上行通道合法帧必须精确推送至虚拟麦克风源"
    );
    assert_eq!(final_stats.headset_mic_allowed_frames, 4);
    assert_eq!(final_stats.headset_mic_blocked_policy, 2);
    assert_eq!(final_stats.headset_mic_invalid_frames, 1);

    agent.shutdown().await;
}
