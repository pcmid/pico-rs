use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bitstream_and_openxr_helpers::*;
use crate::bitstream_verifier::{LocalBitstreamVerifierSink, codec_ffmpeg_demuxer_name};
use crate::harness::*;
use ash::vk;
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessSourceRect, PreprocessTextureViewDesc,
};
use pico_agent::runtime::start_agent_runtime;
use pico_agent::video_encoder::{
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VulkanVideoBackend,
};
use pico_agent::wireless_stream::{VrEncodeScalingMode, VrStereoEncodeConfig};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event};
use pico_protocol::frame::CHANNEL_DEFAULT_PICO_CONNECT;
use pico_protocol::media::{compute_desktop_bitrate_kbps, split_video_frame_payload};
use pico_protocol::messages::{
    ChangeDisplayStreamingParamRequest, ConnectionType, ControlTrack, DEFAULT_SESSION_NAME,
    DisplayResolution, DisplayStreamingParam, LaunchSteamVrRequest, SessionActionType,
    SessionParam, SetDisplayResolutionRequest, SetStreamingSessionParamResponse,
    StartDisplayStreamingRequest, StartSteamVrStreamingRequest, TrackDirection, TransportParam,
    VideoCodecKind, VideoTrack,
};

// =============================================================================
// 测试 6 [P1 回归]：单屏完整 7 步切分辨率 frame_index 仅归零 1 次，且 60 -> 90 fps 切换透传生效不归零
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_p1_desktop_7step_resize_resets_frame_index_once_and_fps_60_to_90_e2e() {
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
    let mut cfg = build_isolated_agent_config(&tmp, "p1-7step-fps");
    cfg.desktop_frame_provider_factory = Some(Arc::new(|_ctx, w, h| {
        Ok(Box::new(SyntheticDesktopProvider {
            width: w,
            height: h,
            frame_seq: 0,
        }))
    }));
    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;

    // 1) 起流 1280x720@60
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "s7-start".to_owned(),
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
    let start_req = match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => *r,
        other => panic!("期望 SetStreamingSessionParamRequest, 实际: {other:?}"),
    };
    let _ = hmd.recv_next_ch1().await; // StartDisplayStreamingResponse
    let sp = start_req.session_param.as_ref().unwrap();
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: start_req.request_id.clone(),
                action_type: SessionActionType::Desktop.as_i32(),
                session_param: Some(SessionParam {
                    session_id: sp.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: Vec::new(),
                    video_tracks: vec![VideoTrack {
                        track_id: sp.video_tracks[0].track_id.clone(),
                        display_or_eye_name: "359063537".to_owned(),
                        codec_param: sp.video_tracks[0].codec_param.clone(),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 5,
                        }),
                        framing: sp.video_tracks[0].framing.clone(),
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

    // 接收初始 3 帧 (0, 1, 2)
    let mut init_count = 0u32;
    while init_count < 3 {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            assert_eq!(hdr.frame_index, init_count);
            init_count += 1;
        }
    }

    // 2) 执行完整 7 步切分辨率 (1280x720@60 -> 640x360@60)：
    //    Step 1: SetDisplayResolutionRequest -> Step 2-3: Resp + Layout
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "s7-res".to_owned(),
            display_id: "359063537".to_owned(),
            resolution: Some(DisplayResolution {
                width: 640.0,
                height: 360.0,
                scale: 1.0,
            }),
        }),
    ))
    .await;

    let mut zero_resets = 0usize;
    let mut post_resize_last_fidx: Option<u32> = None;
    let mut post_resize_hevc = Vec::<u8>::new();
    let mut post_resize_frames = 0usize;

    let mut got_set_res_resp = false;
    let mut got_layout = false;
    while !(got_set_res_resp && got_layout) {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            if hdr.frame_index == 0 {
                zero_resets += 1;
                post_resize_last_fidx = Some(0);
                post_resize_hevc.extend_from_slice(bs);
                post_resize_frames = 1;
            } else if let Some(prev) = post_resize_last_fidx {
                assert_eq!(hdr.frame_index, prev + 1);
                post_resize_last_fidx = Some(hdr.frame_index);
                post_resize_hevc.extend_from_slice(bs);
                post_resize_frames += 1;
            }
        } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            match decode_ch1_event(&f.payload).unwrap() {
                Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(r)) => {
                    assert_eq!(r.result.unwrap().result_code, 0);
                    got_set_res_resp = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(_)) => {
                    got_layout = true;
                }
                _ => {}
            }
        }
    }

    // 等待切分辨率后的 frame_index=0 首帧先落地，再发 Step 4 ChangeDisplayStreamingParamRequest
    while post_resize_last_fidx.is_none_or(|v| v < 1) {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            if hdr.frame_index == 0 {
                zero_resets += 1;
                post_resize_last_fidx = Some(0);
                post_resize_hevc.extend_from_slice(bs);
                post_resize_frames = 1;
            } else if let Some(prev) = post_resize_last_fidx {
                assert_eq!(hdr.frame_index, prev + 1);
                post_resize_last_fidx = Some(hdr.frame_index);
                post_resize_hevc.extend_from_slice(bs);
                post_resize_frames += 1;
            }
        }
    }

    // Step 4: ChangeDisplayStreamingParamRequest(640x360@60) -> Step 5-6: SetStreamingSessionParamRequest + Resp
    let expected_60_kbps = compute_desktop_bitrate_kbps(640, 360, 60);
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::ChangeDisplayStreamingParamRequest(ChangeDisplayStreamingParamRequest {
            request_id: "s7-chg".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "359063537".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 640.0,
                    height: 360.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: expected_60_kbps,
                reason: None,
                capture_resolution: None,
            }],
        }),
    ))
    .await;

    let mut chg_session_req = None;
    let mut got_chg_resp = false;
    while chg_session_req.is_none() || !got_chg_resp {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            if hdr.frame_index == 0 {
                zero_resets += 1;
            }
            let prev = post_resize_last_fidx.unwrap();
            assert_eq!(
                hdr.frame_index,
                prev + 1,
                "Step 4 ChangeDisplayStreamingParamRequest 不得重复归零 frame_index"
            );
            post_resize_last_fidx = Some(hdr.frame_index);
            post_resize_hevc.extend_from_slice(bs);
            post_resize_frames += 1;
        } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            match decode_ch1_event(&f.payload).unwrap() {
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
                    chg_session_req = Some(*r);
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::ChangeDisplayStreamingParamResponse(r)) => {
                    assert_eq!(r.result.unwrap().result_code, 0);
                    got_chg_resp = true;
                }
                _ => {}
            }
        }
    }

    // Step 7: SetStreamingSessionParamResponse(Desktop)
    let chg_req = chg_session_req.unwrap();
    let chg_sp = chg_req.session_param.as_ref().unwrap();
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: chg_req.request_id.clone(),
                action_type: SessionActionType::Desktop.as_i32(),
                session_param: Some(SessionParam {
                    session_id: chg_sp.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: Vec::new(),
                    video_tracks: vec![VideoTrack {
                        track_id: chg_sp.video_tracks[0].track_id.clone(),
                        display_or_eye_name: "359063537".to_owned(),
                        codec_param: chg_sp.video_tracks[0].codec_param.clone(),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 5,
                        }),
                        framing: chg_sp.video_tracks[0].framing.clone(),
                        src_width: 640,
                        src_height: 360,
                        display_width: 640,
                        display_height: 360,
                    }],
                    control_track: Some(ControlTrack {
                        track_id: chg_sp.control_track.as_ref().unwrap().track_id.clone(),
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

    // 再收 3 帧核验 Step 7 也不归零
    let target_after_step7 = post_resize_last_fidx.unwrap() + 3;
    while post_resize_last_fidx.unwrap() < target_after_step7 {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            if hdr.frame_index == 0 {
                zero_resets += 1;
            }
            let prev = post_resize_last_fidx.unwrap();
            assert_eq!(
                hdr.frame_index,
                prev + 1,
                "Step 7 SetStreamingSessionParamResponse 不得重复归零 frame_index"
            );
            post_resize_last_fidx = Some(hdr.frame_index);
            post_resize_hevc.extend_from_slice(bs);
            post_resize_frames += 1;
        }
    }
    assert_eq!(
        zero_resets, 1,
        "完整 7 步切分辨率流程中 frame_index 必须严格仅归零 1 次"
    );
    verify_bitstream_with_ffprobe_and_ffmpeg(
        &post_resize_hevc,
        "hevc",
        "hevc",
        640,
        384,
        post_resize_frames,
    );

    // 3) 物理屏请求超限 90 Hz 必须钳制到 60 Hz 上限（4K@60 / 81,920 kbps 约束），再验证 60 Hz -> 30 Hz 热切不归零 frame_index 且更新 SPS/VUI 为 30/1
    let bitrate_90 = compute_desktop_bitrate_kbps(640, 360, 90);
    let expected_clamped_60_kbps = compute_desktop_bitrate_kbps(640, 360, 60);
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::ChangeDisplayStreamingParamRequest(ChangeDisplayStreamingParamRequest {
            request_id: "s7-fps90-clamped".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "359063537".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 640.0,
                    height: 360.0,
                    scale: 1.0,
                }),
                frame_rate: 90,
                bitrate_kbps: bitrate_90,
                reason: None,
                capture_resolution: None,
            }],
        }),
    ))
    .await;

    let mut got_clamped_60_req = false;
    let clamp_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < clamp_deadline && !got_clamped_60_req {
        let f = hmd.recv_mux().await;
        if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            if let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))) =
                decode_ch1_event(&f.payload)
            {
                let vc = r.session_param.as_ref().unwrap().video_tracks[0]
                    .codec_param
                    .as_ref()
                    .unwrap();
                assert_eq!(vc.frame_rate, 60, "物理屏请求 90 Hz 必须钳制到 60 Hz 上限");
                assert_eq!(vc.bitrate_kbps, expected_clamped_60_kbps);
                got_clamped_60_req = true;
            }
            continue;
        }
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            let prev = post_resize_last_fidx.unwrap();
            assert_eq!(hdr.frame_index, prev + 1);
            post_resize_last_fidx = Some(hdr.frame_index);
        }
    }
    assert!(
        got_clamped_60_req,
        "应收到物理屏钳制回 60 Hz 的 SetStreamingSessionParamRequest"
    );

    // 同分辨率物理屏合法切帧率 60 Hz -> 30 Hz：不归零 frame_index，且更新 SPS/VUI 为 30/1
    let bitrate_30 = compute_desktop_bitrate_kbps(640, 360, 30);
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::ChangeDisplayStreamingParamRequest(ChangeDisplayStreamingParamRequest {
            request_id: "s7-fps30".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "359063537".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 640.0,
                    height: 360.0,
                    scale: 1.0,
                }),
                frame_rate: 30,
                bitrate_kbps: bitrate_30,
                reason: None,
                capture_resolution: None,
            }],
        }),
    ))
    .await;

    let mut got_fps30_req = false;
    let mut fps30_hevc = Vec::<u8>::new();
    let mut fps30_frames = 0usize;
    let mut saw_fps30_idr = false;
    let fps_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < fps_deadline && !(got_fps30_req && saw_fps30_idr && fps30_frames >= 3) {
        let f = hmd.recv_mux().await;
        if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            if let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))) =
                decode_ch1_event(&f.payload)
            {
                let vc = r.session_param.as_ref().unwrap().video_tracks[0]
                    .codec_param
                    .as_ref()
                    .unwrap();
                assert_eq!(vc.frame_rate, 30);
                got_fps30_req = true;
            }
            continue;
        }
        if f.channel != 0x05 {
            continue;
        }
        let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
        let prev = post_resize_last_fidx.unwrap();
        assert_eq!(
            hdr.frame_index,
            prev + 1,
            "仅切帧率 60 -> 30 不得归零 frame_index: prev={prev}, got={}",
            hdr.frame_index
        );
        post_resize_last_fidx = Some(hdr.frame_index);
        if !saw_fps30_idr && contains_hevc_idr_nal(bs) {
            saw_fps30_idr = true;
            fps30_hevc.extend_from_slice(bs);
            fps30_frames = 1;
        } else if saw_fps30_idr {
            fps30_hevc.extend_from_slice(bs);
            fps30_frames += 1;
        }
    }
    assert!(
        got_fps30_req,
        "应收到 30 Hz 的 SetStreamingSessionParamRequest"
    );
    assert!(
        saw_fps30_idr && fps30_frames >= 3,
        "切帧率 60 -> 30 后应平滑补发带新 SPS/VUI 参数集的 IDR 与后续帧"
    );
    verify_bitstream_with_ffprobe_and_ffmpeg(&fps30_hevc, "hevc", "hevc", 640, 384, fps30_frames);
    assert_eq!(
        probe_bitstream_r_frame_rate(&fps30_hevc, "hevc"),
        "30/1",
        "切帧率 60 -> 30 后输出码流 SPS/VUI r_frame_rate 应更新为 30/1"
    );

    agent.shutdown().await;
}

// =============================================================================
// 测试 7 [P1 回归]：编码器 reconfigure(60 -> 90 fps) 单元/真 GPU 验证 + VR 显式配置 HEVC 能力验证
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_p1_encoder_fps_60_to_90_reconfigure_and_vr_explicit_hevc_override_e2e() {
    // 1) 真 GPU VulkanVideoBackend 60 -> 90 fps 热更新验证（验证 config.fps、SPS/VUI 头部变化与 ffprobe 90/1）
    let _gpu_guard = M2B_GPU_LOCK.lock().await;
    let probe_ctx = match VulkanGpuContext::new_default() {
        Ok(ctx) => ctx,
        Err(err) => {
            eprintln!("[skip] 无可用 Vulkan GPU: {err}");
            return;
        }
    };
    if !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 ffmpeg");
        return;
    }

    let mut profiles_to_test = Vec::new();
    if probe_ctx.supports_vulkan_video_h265() {
        profiles_to_test.push(VideoCodecProfile::Hevc8Bit);
    }
    if probe_ctx.supports_vulkan_video_h264() {
        profiles_to_test.push(VideoCodecProfile::H264);
    }

    for profile in profiles_to_test {
        let mut enc_cfg = VideoEncoderConfig::new(profile, 640, 384, 60, 8_000_000);
        enc_cfg.gop_size = 0;
        let mut encoder = VulkanVideoBackend::new(Arc::clone(&probe_ctx), enc_cfg).unwrap();
        let mut preprocess = FramePreprocessPass::new(
            Arc::clone(&probe_ctx),
            640,
            384,
            profile.required_input_format(),
        )
        .unwrap();
        let header_60 = encoder.header_annex_b().to_vec();

        let rgba = vec![0x40u8; 640 * 384 * 4];
        let encode_one = |enc: &mut VulkanVideoBackend, pre: &mut FramePreprocessPass, pts: i64| {
            let uploaded = pre
                .upload_cpu_pixels(&rgba, 640, 384, 640 * 4, vk::Format::R8G8B8A8_UNORM)
                .unwrap();
            let target = enc.prepare_input_target();
            pre.process_frame(
                &PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: uploaded.image,
                        cached_view: Some(uploaded.view),
                        format: uploaded.format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    },
                    swap_rb: false,
                    flip_y: false,
                },
                None,
                Some(target),
                || {},
            )
            .unwrap();
            enc.encode_prepared_frame(pts).unwrap()
        };

        let expected_r_frame_rate = |fps: u32| match profile {
            // ITU-T H.264 Annex E 规范中 time_scale = 2 * fps (场时钟)，ffprobe 裸流 r_frame_rate 报告 2*fps/1
            VideoCodecProfile::H264 => format!("{}/1", fps * 2),
            VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => format!("{fps}/1"),
        };

        let mut seg60 = Vec::new();
        for i in 0..2i64 {
            seg60.extend_from_slice(
                &encode_one(&mut encoder, &mut preprocess, i * 16_666_667).annex_b_data,
            );
        }
        assert_eq!(
            probe_bitstream_r_frame_rate(&seg60, codec_ffmpeg_demuxer_name(profile)),
            expected_r_frame_rate(60),
            "{profile:?} 初始 60 fps 的 ffprobe r_frame_rate 不匹配"
        );
        assert_sps_vui_timing_matches(&seg60, profile, 60);

        // 仅改帧率 60 -> 90，分辨率不变
        encoder.reconfigure(640, 384, 90).unwrap();
        assert_eq!(encoder.config().fps, 90);
        assert_ne!(
            encoder.header_annex_b(),
            header_60.as_slice(),
            "{profile:?} 切换 60 -> 90 fps 后 SPS/VUI 参数集字节必须更新"
        );

        let mut seg90 = Vec::new();
        for i in 0..3i64 {
            let pkt = encode_one(&mut encoder, &mut preprocess, (i + 10) * 11_111_111);
            if i == 0 {
                assert!(
                    pkt.is_keyframe,
                    "切帧率后的首帧必须平滑补发带新 SPS/VUI 的 IDR"
                );
            }
            seg90.extend_from_slice(&pkt.annex_b_data);
        }
        let demux = codec_ffmpeg_demuxer_name(profile);
        verify_bitstream_with_ffprobe_and_ffmpeg(&seg90, demux, demux, 640, 384, 3);
        assert_eq!(
            probe_bitstream_r_frame_rate(&seg90, demux),
            expected_r_frame_rate(90),
            "{profile:?} 切换 60 -> 90 fps 后 ffprobe r_frame_rate 必须按规范更新"
        );
        assert_sps_vui_timing_matches(&seg90, profile, 90);
    }

    // 3) VR 显式配置 VideoCodecProfile::Hevc8Bit 仍可正常协商 codec=2 / "hevc"
    if probe_ctx.supports_vulkan_video_h265() {
        drop(probe_ctx);
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = build_isolated_agent_config(&tmp, "vr-hevc-override");
        cfg.vr_encode_config = VrStereoEncodeConfig {
            src_eye_width: 640,
            src_eye_height: 640,
            scaling_mode: VrEncodeScalingMode::LinearDirect,
            preferred_codec: VideoCodecProfile::Hevc8Bit,
            total_bitrate_mbps: 40,
            refresh_rate: 90,
        };
        let agent = start_agent_runtime(cfg).await.unwrap();
        let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;
        hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::LaunchSteamVrRequest(
            LaunchSteamVrRequest {
                request_id: "vr-hevc-launch-1".to_owned(),
            },
        )))
        .await;
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
                request_id: "vr-hevc-1".to_owned(),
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
        assert!(vr_req.config_json.contains("\"hevc\""));
        let vr_sp = vr_req.session_param.unwrap();
        assert_eq!(
            vr_sp.video_tracks[0].codec_param.as_ref().unwrap().codec,
            VideoCodecKind::Hevc.as_i32()
        );
        assert_eq!(
            vr_sp.video_tracks[1].codec_param.as_ref().unwrap().codec,
            VideoCodecKind::Hevc.as_i32()
        );
        agent.shutdown().await;
    }
}
