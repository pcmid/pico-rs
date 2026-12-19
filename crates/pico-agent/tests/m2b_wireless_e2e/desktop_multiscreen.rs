use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bitstream_and_openxr_helpers::*;
use crate::bitstream_verifier::LocalBitstreamVerifierSink;
use crate::harness::*;
use crate::in_memory_vdisp;
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::runtime::start_agent_runtime;
use pico_ipc::control::ActiveStreamingMode;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event};
use pico_protocol::frame::CHANNEL_DEFAULT_PICO_CONNECT;
use pico_protocol::media::{
    ANNEX_B_START_CODE_4, encode_idr_request_mux_frame, split_video_frame_payload,
};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ChangeDisplayStreamingParamRequest, CloseDisplayRequest,
    ConnectionType, ControlTrack, DEFAULT_SESSION_NAME, DisplayResolution, DisplayStreamingParam,
    SessionActionType, SessionParam, SetStreamingSessionParamResponse,
    StartDisplayStreamingRequest, StopDisplayStreamingRequest, TrackDirection, TransportParam,
    VideoTrack,
};

// =============================================================================
// 测试 5 [P1 回归]：桌面双屏 (主屏 Ch 0x05 + 虚拟屏 PICODisplay0 Ch 0x07) 建流、按轨 0xbd 0x01 IDR、
//                  主屏 frame_index 全程连续不归零、关屏/单屏停流清理无幽灵轨与最终 Transition
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_p1_desktop_multiscreen_vdisp_idr_continuity_and_close_cleanup_e2e() {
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
    let mut cfg = build_isolated_agent_config(&tmp, "p1-multiscreen");
    cfg.virtual_display_provider = Some(Arc::new(
        in_memory_vdisp::InMemoryVirtualOutputProvider::new(),
    ));
    cfg.desktop_frame_provider_factory = Some(Arc::new(|_ctx, w, h| {
        Ok(Box::new(SyntheticDesktopProvider {
            width: w,
            height: h,
            frame_seq: 0,
        }))
    }));
    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;

    // 1) 启动主物理屏 1280x720@60 -> HMD Ch 0x05
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "ms-start-1".to_owned(),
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
    let req1 = match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => *r,
        other => panic!("期望 SetStreamingSessionParamRequest, 实际: {other:?}"),
    };
    let _ = hmd.recv_next_ch1().await; // StartDisplayStreamingResponse
    let sp1 = req1.session_param.as_ref().unwrap();
    assert_eq!(sp1.video_tracks.len(), 1);
    let primary_track_id = sp1.video_tracks[0].track_id.clone();

    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: req1.request_id.clone(),
                action_type: SessionActionType::Desktop.as_i32(),
                session_param: Some(SessionParam {
                    session_id: sp1.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: Vec::new(),
                    video_tracks: vec![VideoTrack {
                        track_id: primary_track_id.clone(),
                        display_or_eye_name: "359063537".to_owned(),
                        codec_param: sp1.video_tracks[0].codec_param.clone(),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 5,
                        }),
                        framing: sp1.video_tracks[0].framing.clone(),
                        src_width: 1280,
                        src_height: 720,
                        display_width: 1280,
                        display_height: 720,
                    }],
                    control_track: Some(ControlTrack {
                        track_id: sp1.control_track.as_ref().unwrap().track_id.clone(),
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

    let mut last_primary_fidx: Option<u32> = None;
    let check_primary_monotonic = |last: &mut Option<u32>, fidx: u32, stage: &str| {
        if let Some(prev) = *last {
            assert_eq!(
                fidx,
                prev + 1,
                "[{stage}] 主屏 Ch 0x05 frame_index 必须严格单调连续且绝不归零: prev={prev}, got={fidx}"
            );
        } else {
            assert_eq!(fidx, 0, "[{stage}] 主屏首帧 frame_index 必须为 0");
        }
        *last = Some(fidx);
    };

    // 收到主屏前 4 帧 (0..=3)
    while last_primary_fidx.is_none_or(|v| v < 3) {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            check_primary_monotonic(&mut last_primary_fidx, hdr.frame_index, "primary-init");
        }
    }

    // 2) AddVirtualDisplayRequest -> 新增虚拟屏 PICODisplay0
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "ms-vdisp-1".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    let mut vdisp_id = String::new();
    let mut got_vdisp_update = false;
    while vdisp_id.is_empty() || !got_vdisp_update {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            check_primary_monotonic(&mut last_primary_fidx, hdr.frame_index, "after-add-vdisp");
        } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            match decode_ch1_event(&f.payload).unwrap() {
                Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
                    assert_eq!(r.result.unwrap().result_code, 0);
                    let info = r.display_info.unwrap();
                    assert_eq!(info.display_name, "PICODisplay0");
                    vdisp_id = info.display_id;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(u)) if u.add_flag => {
                    got_vdisp_update = true;
                }
                _ => {}
            }
        }
    }

    // 3) 对 PICODisplay0 发 StartDisplayStreamingRequest (640x360@90 -> 对齐 640x384)
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "ms-start-2".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: vdisp_id.clone(),
                resolution: Some(DisplayResolution {
                    width: 640.0,
                    height: 360.0,
                    scale: 1.0,
                }),
                frame_rate: 90,
                bitrate_kbps: 12_000,
                reason: None,
                capture_resolution: None,
            }],
        }),
    ))
    .await;

    let mut req2 = None;
    let mut got_start2_resp = false;
    while req2.is_none() || !got_start2_resp {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            check_primary_monotonic(&mut last_primary_fidx, hdr.frame_index, "start-vdisp-req");
        } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            match decode_ch1_event(&f.payload).unwrap() {
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
                    req2 = Some(*r);
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(r)) => {
                    assert_eq!(r.result.unwrap().result_code, 0);
                    got_start2_resp = true;
                }
                _ => {}
            }
        }
    }
    let req2 = req2.unwrap();
    let sp2 = req2.session_param.as_ref().unwrap();
    assert_eq!(sp2.video_tracks.len(), 2);
    assert_eq!(sp2.video_tracks[0].display_or_eye_name, "359063537");
    assert_eq!(sp2.video_tracks[1].display_or_eye_name, vdisp_id);
    assert_eq!(
        sp2.video_tracks[0].transport.as_ref().unwrap().channel_id,
        5
    );
    let vdisp_pc_fb_ch = sp2.video_tracks[1].transport.as_ref().unwrap().channel_id as u8;
    assert_eq!(vdisp_pc_fb_ch, 6);
    assert_eq!(
        sp2.video_tracks[1]
            .codec_param
            .as_ref()
            .unwrap()
            .coded_height,
        384
    );

    // 4) 头显回复双屏 SetStreamingSessionParamResponse：主屏 ch=5, PICODisplay0 ch=7
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: req2.request_id.clone(),
                action_type: SessionActionType::Desktop.as_i32(),
                session_param: Some(SessionParam {
                    session_id: sp2.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: Vec::new(),
                    video_tracks: vec![
                        VideoTrack {
                            track_id: sp2.video_tracks[0].track_id.clone(),
                            display_or_eye_name: "359063537".to_owned(),
                            codec_param: sp2.video_tracks[0].codec_param.clone(),
                            transport: Some(TransportParam {
                                connection_type: ConnectionType::Tcp.as_i32(),
                                direction: TrackDirection::Recv.as_i32(),
                                channel_id: 5,
                            }),
                            framing: sp2.video_tracks[0].framing.clone(),
                            src_width: 1280,
                            src_height: 720,
                            display_width: 1280,
                            display_height: 720,
                        },
                        VideoTrack {
                            track_id: sp2.video_tracks[1].track_id.clone(),
                            display_or_eye_name: vdisp_id.clone(),
                            codec_param: sp2.video_tracks[1].codec_param.clone(),
                            transport: Some(TransportParam {
                                connection_type: ConnectionType::Tcp.as_i32(),
                                direction: TrackDirection::Recv.as_i32(),
                                channel_id: 7,
                            }),
                            framing: sp2.video_tracks[1].framing.clone(),
                            src_width: 640,
                            src_height: 360,
                            display_width: 640,
                            display_height: 360,
                        },
                    ],
                    control_track: Some(ControlTrack {
                        track_id: sp2.control_track.as_ref().unwrap().track_id.clone(),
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

    // 5) 验证第 2 轨 Ch 0x07 发出真实合成画面 HEVC IDR (frame_index=0)，然后对第 2 轨逆向通道发 0xbd 0x01 精确触发第 2 轨补发 IDR
    let mut vdisp_init_hevc = Vec::<u8>::new();
    let mut vdisp_frames = 0usize;
    let mut vdisp_idr_requested = false;
    let mut saw_vdisp_on_demand_idr = false;
    let mut primary_idr_after_vdisp_req = false;
    let dual_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dual_deadline && !saw_vdisp_on_demand_idr {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            check_primary_monotonic(&mut last_primary_fidx, hdr.frame_index, "dual-active");
            if vdisp_idr_requested && contains_hevc_idr_nal(bs) {
                primary_idr_after_vdisp_req = true;
            }
        } else if f.channel == 0x07 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            assert_eq!(&bs[0..4], &ANNEX_B_START_CODE_4);
            if vdisp_frames == 0 {
                assert_eq!(hdr.frame_index, 0);
                assert!(
                    contains_hevc_idr_nal(bs),
                    "虚拟屏第 2 轨初始帧应为 HEVC IDR"
                );
                vdisp_init_hevc.extend_from_slice(bs);
                vdisp_frames = 1;
                vdisp_idr_requested = true;
                hmd.send_raw(&encode_idr_request_mux_frame(vdisp_pc_fb_ch).unwrap())
                    .await;
            } else {
                assert_eq!(
                    hdr.frame_index, vdisp_frames as u32,
                    "第 2 轨按需 IDR 不得归零 frame_index"
                );
                vdisp_init_hevc.extend_from_slice(bs);
                vdisp_frames += 1;
                if contains_hevc_idr_nal(bs) {
                    saw_vdisp_on_demand_idr = true;
                }
            }
        }
    }
    assert!(
        saw_vdisp_on_demand_idr,
        "第 2 轨必须输出初始真实画面 IDR 并响应 0xbd 0x01 补发 IDR"
    );
    assert!(
        !primary_idr_after_vdisp_req,
        "发往第 2 轨反馈通道的 0xbd 0x01 不得误触发主屏 IDR"
    );
    let vdisp_rgb = verify_bitstream_with_ffprobe_and_ffmpeg(
        &vdisp_init_hevc,
        "hevc",
        "hevc",
        640,
        384,
        vdisp_frames,
    );
    // 抽检虚拟屏非纯黑真实解码画面（绝非伪造黑屏）+ 底部 24px 64px 对齐黑边
    let top_left_off = ((90usize) * 640 + 160usize) * 3;
    assert!(
        vdisp_rgb[top_left_off] > 120,
        "虚拟屏解码左上象限应为真实非黑测试画面（绝非伪造黑屏）: {:?}",
        &vdisp_rgb[top_left_off..top_left_off + 3]
    );
    let pad_off = ((372usize) * 640 + 320usize) * 3;
    assert!(
        vdisp_rgb[pad_off] < 24 && vdisp_rgb[pad_off + 1] < 24 && vdisp_rgb[pad_off + 2] < 24,
        "虚拟屏 64px 高度对齐底部填充行 (360..384) 应为黑边: {:?}",
        &vdisp_rgb[pad_off..pad_off + 3]
    );

    // 6) M8：修改第 2 屏分辨率 640x360 -> 800x480 (宽高双 64 对齐为 832x512)：仅第 2 屏归零重发 IDR，主屏 frame_index 仍严格连续
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::ChangeDisplayStreamingParamRequest(ChangeDisplayStreamingParamRequest {
            request_id: "ms-vdisp-resize".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: vdisp_id.clone(),
                resolution: Some(DisplayResolution {
                    width: 800.0,
                    height: 480.0,
                    scale: 1.0,
                }),
                frame_rate: 90,
                bitrate_kbps: 18_000,
                reason: None,
                capture_resolution: None,
            }],
        }),
    ))
    .await;
    let mut resize_req = None;
    let mut saw_vdisp_resized_idr = false;
    let mut vdisp_resized_bs = Vec::<u8>::new();
    let vdisp_resize_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < vdisp_resize_deadline && !(resize_req.is_some() && saw_vdisp_resized_idr)
    {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            check_primary_monotonic(&mut last_primary_fidx, hdr.frame_index, "vdisp-resize");
        } else if f.channel == 0x07 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            if hdr.frame_index == 0 && contains_hevc_idr_nal(bs) {
                vdisp_resized_bs.extend_from_slice(bs);
                saw_vdisp_resized_idr = true;
            }
        } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))) =
                decode_ch1_event(&f.payload)
        {
            resize_req = Some(*r);
        }
    }
    assert!(
        saw_vdisp_resized_idr,
        "第 2 屏改分辨率后应以 frame_index=0 输出新 IDR"
    );
    let resized_rgb =
        verify_bitstream_with_ffprobe_and_ffmpeg(&vdisp_resized_bs, "hevc", "hevc", 832, 512, 1);
    let right_pad_off = (240 * 832 + 816) * 3;
    assert!(
        resized_rgb[right_pad_off] < 24
            && resized_rgb[right_pad_off + 1] < 24
            && resized_rgb[right_pad_off + 2] < 24,
        "桌面 64px 宽度对齐右侧填充列 (800..832) 应为黑边: {:?}",
        &resized_rgb[right_pad_off..right_pad_off + 3]
    );

    // 7) 主屏仍在串流时收到 CloseDisplayRequest(vdisp_id)：清理虚拟屏 worker 与轨，主屏不断流且无幽灵轨
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(
        CloseDisplayRequest {
            request_id: "ms-close-vdisp".to_owned(),
            display_id: vec![vdisp_id.clone()],
        },
    )))
    .await;
    let mut got_close_resp = false;
    let mut got_close_update = false;
    let mut close_reneg_req = None;
    let close_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < close_deadline
        && !(got_close_resp && got_close_update && close_reneg_req.is_some())
    {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            check_primary_monotonic(&mut last_primary_fidx, hdr.frame_index, "close-vdisp");
        } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            match decode_ch1_event(&f.payload).unwrap() {
                Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayResponse(r)) => {
                    assert_eq!(r.result.unwrap().result_code, 0);
                    got_close_resp = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(u)) if !u.add_flag => {
                    got_close_update = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
                    close_reneg_req = Some(*r);
                }
                _ => {}
            }
        }
    }
    let close_reneg_req = close_reneg_req.expect("关闭活跃虚拟屏后应重协商仅保留主屏轨");
    assert_eq!(
        close_reneg_req.action_type,
        SessionActionType::Desktop.as_i32()
    );
    let close_sp = close_reneg_req.session_param.as_ref().unwrap();
    assert_eq!(close_sp.video_tracks.len(), 1);
    assert_eq!(close_sp.video_tracks[0].display_or_eye_name, "359063537");

    // 确认关闭虚拟屏后主屏至少继续推送 3 帧且 frame_index 无断档，随后再次重协商不含幽灵轨
    let target_fidx = last_primary_fidx.unwrap() + 3;
    while last_primary_fidx.unwrap() < target_fidx {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            check_primary_monotonic(&mut last_primary_fidx, hdr.frame_index, "after-close-vdisp");
        }
    }

    // 8) 再新增并起流第 2 块虚拟屏，然后对其发单屏 StopDisplayStreamingRequest(vdisp2_id)：
    //    必须保持 Desktop 模式与主屏不断流，而非发 Transition 回 Idle
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "ms-vdisp-2".to_owned(),
            frame_rate: 60,
        }),
    ))
    .await;
    let mut vdisp2_id = String::new();
    while vdisp2_id.is_empty() {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            check_primary_monotonic(&mut last_primary_fidx, hdr.frame_index, "add-vdisp2");
        } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r))) =
                decode_ch1_event(&f.payload)
        {
            vdisp2_id = r.display_info.unwrap().display_id;
        }
    }
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "ms-start-vdisp2".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: vdisp2_id.clone(),
                resolution: Some(DisplayResolution {
                    width: 640.0,
                    height: 360.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 10_000,
                reason: None,
                capture_resolution: None,
            }],
        }),
    ))
    .await;
    let mut start_v2_req = None;
    while start_v2_req.is_none() {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            check_primary_monotonic(&mut last_primary_fidx, hdr.frame_index, "start-vdisp2");
        } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))) =
                decode_ch1_event(&f.payload)
        {
            start_v2_req = Some(*r);
        }
    }
    let start_v2_sp = start_v2_req.unwrap().session_param.unwrap();
    assert_eq!(start_v2_sp.video_tracks.len(), 2);
    assert!(
        start_v2_sp
            .video_tracks
            .iter()
            .all(|t| t.display_or_eye_name != vdisp_id),
        "后续重协商绝不能包含已关闭虚拟屏的幽灵轨"
    );

    // 单屏停流 vdisp2_id
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StopDisplayStreamingRequest(StopDisplayStreamingRequest {
            request_id: "ms-stop-vdisp2".to_owned(),
            reason_or_flag: 1,
            display_id: vdisp2_id.clone(),
        }),
    ))
    .await;
    let mut stop_v2_session_req = None;
    let mut got_stop_v2_resp = false;
    while stop_v2_session_req.is_none() || !got_stop_v2_resp {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            check_primary_monotonic(&mut last_primary_fidx, hdr.frame_index, "stop-vdisp2");
        } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            match decode_ch1_event(&f.payload).unwrap() {
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
                    stop_v2_session_req = Some(*r);
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::StopDisplayStreamingResponse(r))
                    if r.request_id == "ms-stop-vdisp2" =>
                {
                    assert_eq!(r.result.unwrap().result_code, 0);
                    got_stop_v2_resp = true;
                }
                _ => {}
            }
        }
    }
    let stop_v2_req = stop_v2_session_req.unwrap();
    assert_eq!(
        stop_v2_req.action_type,
        SessionActionType::Desktop.as_i32(),
        "双屏仅停其中一块虚拟屏时必须保持 Desktop 模式不断流"
    );
    assert_eq!(stop_v2_req.session_param.unwrap().video_tracks.len(), 1);
    assert_eq!(
        agent.state_rx.borrow().streaming_telemetry.mode,
        ActiveStreamingMode::Desktop
    );

    // 9) 最后停掉主屏：所有活跃桌面轨清空 -> 发出 Transition (空 video_tracks) 并退回 Idle
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StopDisplayStreamingRequest(StopDisplayStreamingRequest {
            request_id: "ms-stop-primary".to_owned(),
            reason_or_flag: 1,
            display_id: "359063537".to_owned(),
        }),
    ))
    .await;
    let mut got_transition = false;
    let mut got_stop_primary_resp = false;
    while !(got_transition && got_stop_primary_resp) {
        let f = hmd.recv_mux().await;
        if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            match decode_ch1_event(&f.payload).unwrap() {
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
                    assert_eq!(r.action_type, SessionActionType::Transition.as_i32());
                    assert!(r.session_param.unwrap().video_tracks.is_empty());
                    got_transition = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::StopDisplayStreamingResponse(r))
                    if r.request_id == "ms-stop-primary" =>
                {
                    assert_eq!(r.result.unwrap().result_code, 0);
                    got_stop_primary_resp = true;
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        agent.state_rx.borrow().streaming_telemetry.mode,
        ActiveStreamingMode::Idle
    );

    agent.shutdown().await;
}
