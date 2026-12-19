use std::os::unix::io::AsFd as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bitstream_and_openxr_helpers::*;
use crate::harness::*;
use crate::in_memory_vdisp;
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::runtime::{RuntimeControlCommand, start_agent_runtime};
use pico_ipc::shm::TrackingShmReader;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::frame::encode_mux_frame_bytes;
use pico_protocol::media::{encode_idr_request_mux_frame, split_video_frame_payload};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ConnectionType, ControlTrack, DEFAULT_SESSION_NAME,
    DisplayResolution, DisplayStreamingParam, SessionActionType, SessionParam,
    SetStreamingSessionParamResponse, StartDisplayStreamingRequest, TrackDirection, TransportParam,
    VideoTrack,
};
use pico_protocol::tracking::{
    DevicePoseEvent, SessionControlEvent, TrackedDevicePose, TrackedDeviceType, WireQuatf,
    WireVec3f, encode_session_control_mux_frame,
};
use tokio::sync::oneshot;

// =============================================================================
// 测试 8 [P2 回归]：对端 Ch0 声明 PDC 位于 3..=6（如 4 / 5）且桌面 >=3 屏时动态避让分配通道
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_p2_dynamic_channel_allocation_avoids_pdc_and_supports_3plus_desktop_tracks_e2e() {
    let _gpu_guard = M2B_GPU_LOCK.lock().await;
    let probe_ctx = match VulkanGpuContext::new_default() {
        Ok(ctx) => ctx,
        Err(err) => {
            eprintln!("[skip] 无可用 Vulkan GPU: {err}");
            return;
        }
    };
    if !probe_ctx.supports_vulkan_video_h265() {
        eprintln!("[skip] 当前环境缺少 Vulkan Video HEVC 编码");
        return;
    }
    drop(probe_ctx);

    for (pdc_ch, expected_ctrl_ch, expected_video_fbs) in
        [(4u32, 5u8, [6u8, 7u8, 8u8]), (5u32, 4u8, [6u8, 7u8, 8u8])]
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = build_isolated_agent_config(&tmp, &format!("p2-pdc-{pdc_ch}"));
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
        let mut hmd =
            MockHeadsetTcp::connect_and_authorize_with_pdc(agent.main_tcp_addr, pdc_ch).await;

        // 1) 创建 2 块虚拟屏，加上主屏共 3 条桌面视频轨 (>=3 轨，无 .min(6) 封顶)
        let mut vdisp_ids = Vec::new();
        for i in 0..2 {
            hmd.send_ch1(&Ch1EventEnvelope::Auth(
                AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                    request_id: format!("p2-add-{i}"),
                    frame_rate: 60,
                }),
            ))
            .await;
            let vid = match hmd.recv_next_ch1().await {
                Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
                    r.display_info.unwrap().display_id
                }
                other => panic!("期望 AddVirtualDisplayResponse, 实际: {other:?}"),
            };
            let _ = hmd.recv_next_ch1().await; // UpdateDisplay(add=true)
            vdisp_ids.push(vid);
        }

        // 2) 同时起流 3 条桌面轨（主屏 + PICODisplay0 + PICODisplay1）
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
                request_id: "p2-start-3".to_owned(),
                streaming_params: vec![
                    DisplayStreamingParam {
                        display_id: "359063537".to_owned(),
                        resolution: Some(DisplayResolution {
                            width: 640.0,
                            height: 360.0,
                            scale: 1.0,
                        }),
                        frame_rate: 60,
                        bitrate_kbps: 8_000,
                        reason: None,
                        capture_resolution: None,
                    },
                    DisplayStreamingParam {
                        display_id: vdisp_ids[0].clone(),
                        resolution: Some(DisplayResolution {
                            width: 640.0,
                            height: 360.0,
                            scale: 1.0,
                        }),
                        frame_rate: 60,
                        bitrate_kbps: 8_000,
                        reason: None,
                        capture_resolution: None,
                    },
                    DisplayStreamingParam {
                        display_id: vdisp_ids[1].clone(),
                        resolution: Some(DisplayResolution {
                            width: 640.0,
                            height: 360.0,
                            scale: 1.0,
                        }),
                        frame_rate: 60,
                        bitrate_kbps: 8_000,
                        reason: None,
                        capture_resolution: None,
                    },
                ],
            }),
        ))
        .await;

        let session_req = match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => *r,
            other => panic!("期望 SetStreamingSessionParamRequest, 实际: {other:?}"),
        };
        match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(r)) => {
                assert_eq!(r.result.unwrap().result_code, 0);
            }
            other => panic!("期望 StartDisplayStreamingResponse, 实际: {other:?}"),
        }

        let sp = session_req.session_param.as_ref().unwrap();
        let spk_ch = sp.audio_tracks[0].transport.as_ref().unwrap().channel_id as u8;
        let mic_ch = sp.audio_tracks[1].transport.as_ref().unwrap().channel_id as u8;
        let ctrl_ch = sp
            .control_track
            .as_ref()
            .unwrap()
            .transport
            .as_ref()
            .unwrap()
            .channel_id as u8;
        assert_eq!(sp.video_tracks.len(), 3);
        let fb_chs: Vec<u8> = sp
            .video_tracks
            .iter()
            .map(|vt| vt.transport.as_ref().unwrap().channel_id as u8)
            .collect();

        assert_eq!(spk_ch, 2);
        assert_eq!(mic_ch, 3);
        assert_eq!(ctrl_ch, expected_ctrl_ch);
        assert_eq!(fb_chs, expected_video_fbs);
        for &ch in &[spk_ch, mic_ch, ctrl_ch, fb_chs[0], fb_chs[1], fb_chs[2]] {
            assert_ne!(ch, 0);
            assert_ne!(ch, 1);
            assert_ne!(
                ch, pdc_ch as u8,
                "分配的阶段 2 通道不得与 PDC={pdc_ch} 冲突"
            );
        }

        // 3) 回复 SetStreamingSessionParamResponse：分别给 3 条桌面轨分配 HMD 下行 ch 5 / 7 / 8
        let hmd_out_chs = [5u8, 7u8, 8u8];
        let resp_tracks: Vec<VideoTrack> = sp
            .video_tracks
            .iter()
            .zip(hmd_out_chs)
            .map(|(vt, out_ch)| VideoTrack {
                track_id: vt.track_id.clone(),
                display_or_eye_name: vt.display_or_eye_name.clone(),
                codec_param: vt.codec_param.clone(),
                transport: Some(TransportParam {
                    connection_type: ConnectionType::Tcp.as_i32(),
                    direction: TrackDirection::Recv.as_i32(),
                    channel_id: u32::from(out_ch),
                }),
                framing: vt.framing.clone(),
                src_width: vt.src_width,
                src_height: vt.src_height,
                display_width: vt.display_width,
                display_height: vt.display_height,
            })
            .collect();
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
                SetStreamingSessionParamResponse {
                    request_id: session_req.request_id.clone(),
                    action_type: SessionActionType::Desktop.as_i32(),
                    session_param: Some(SessionParam {
                        session_id: sp.session_id.clone(),
                        session_name: DEFAULT_SESSION_NAME.to_owned(),
                        audio_tracks: Vec::new(),
                        video_tracks: resp_tracks,
                        control_track: Some(ControlTrack {
                            track_id: sp.control_track.as_ref().unwrap().track_id.clone(),
                            transport: Some(TransportParam {
                                connection_type: ConnectionType::Tcp.as_i32(),
                                direction: TrackDirection::Duplex.as_i32(),
                                channel_id: 9,
                            }),
                        }),
                        udp_probe: None,
                    }),
                },
            )),
        ))
        .await;

        // 4) 验证动态控制通道正常接收 90Hz 追踪（不落入 ReservedPeerOwned/DropUnregistered），且 PDC 通道保持保留不报错
        hmd.send_raw(&encode_mux_frame_bytes(pdc_ch as u8, b"pdc-reserved-payload").unwrap())
            .await;
        let pose_mux = encode_session_control_mux_frame(
            ctrl_ch,
            &SessionControlEvent::DevicePose(DevicePoseEvent {
                poses: vec![TrackedDevicePose {
                    device_type: TrackedDeviceType::HmdPrimary.as_i32(),
                    sub_index: 0,
                    is_valid: true,
                    timestamp_ns: 99_000_000_000,
                    position_m: Some(WireVec3f {
                        x: 0.42,
                        y: 1.65,
                        z: -0.18,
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
                }],
            }),
        )
        .unwrap();
        hmd.send_raw(&pose_mux).await;

        let ro_fd = agent.shm_writer.export_readonly_fd().unwrap();
        let shm_reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(pose) = shm_reader.read_latest_pose()
                    && (pose.hmd.pose.position.x - 0.42).abs() < 1e-4
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("动态避让后的 ControlTrack 通道必须正常摄入 90Hz 追踪位姿");

        let (sec_tx, sec_rx) = oneshot::channel();
        agent
            .control_tx
            .send(RuntimeControlCommand::QuerySecurityStats(sec_tx))
            .await
            .unwrap();
        assert_eq!(
            sec_rx.await.unwrap().dropped_unregistered_frames,
            0,
            "动态分配的控制与反馈通道及 PDC 保留通道均不应产生未注册丢帧"
        );

        // 5) 等待 3 条桌面轨全部输出初始帧，再向每条动态反馈通道发 0xbd 0x01 验证 3 轨各自补发按需 IDR
        let mut saw_init = [false; 3];
        let mut sent_idr = [false; 3];
        let mut saw_idr = [false; 3];
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline && !saw_idr.iter().all(|&ok| ok) {
            let f = hmd.recv_mux().await;
            if let Some(idx) = hmd_out_chs.iter().position(|&c| c == f.channel) {
                let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
                if !saw_init[idx] && hdr.frame_index == 0 && contains_hevc_idr_nal(bs) {
                    saw_init[idx] = true;
                } else if sent_idr[idx] && hdr.frame_index > 0 && contains_hevc_idr_nal(bs) {
                    saw_idr[idx] = true;
                }
                if saw_init.iter().all(|&ok| ok) {
                    for i in 0..3 {
                        if !sent_idr[i] {
                            sent_idr[i] = true;
                            hmd.send_raw(&encode_idr_request_mux_frame(fb_chs[i]).unwrap())
                                .await;
                        }
                    }
                }
            }
        }
        assert!(
            saw_init.iter().all(|&ok| ok),
            "PDC={pdc_ch} 下 3 条桌面轨应全部产出初始 IDR: {saw_init:?}"
        );
        assert!(
            saw_idr.iter().all(|&ok| ok),
            "PDC={pdc_ch} 下 3 条动态反馈通道 {fb_chs:?} 的 0xbd 0x01 应全部精确触发按需 IDR: {saw_idr:?}"
        );

        agent.shutdown().await;
    }
}
