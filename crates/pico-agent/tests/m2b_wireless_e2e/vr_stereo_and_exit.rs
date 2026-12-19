use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::bitstream_and_openxr_helpers::*;
use crate::bitstream_verifier::LocalBitstreamVerifierSink;
use crate::harness::*;
use ash::vk;
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::runtime::{RuntimeControlCommand, start_agent_runtime};
use pico_agent::video_encoder::VideoCodecProfile;
use pico_agent::wireless_stream::{VrEncodeScalingMode, VrStereoEncodeConfig};
use pico_ipc::render::{
    AcquireSwapchainImageRequest, BeginFrameRequest, CreateSessionRequest, CreateSwapchainRequest,
    EndFrameRequest, FrameSyncDesc, ProjectionLayerDesc, ProjectionViewDesc,
    ReleaseSwapchainImageRequest, RenderHandshakeRequest, RenderIpcClient, SwapchainSubImageRect,
    WaitFrameRequest, WaitSwapchainImageRequest,
};
use pico_ipc::version::IpcVersion;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event};
use pico_protocol::frame::CHANNEL_DEFAULT_PICO_CONNECT;
use pico_protocol::media::{
    ANNEX_B_START_CODE_4, VideoFrameHeader, encode_idr_request_mux_frame, split_video_frame_payload,
};
use pico_protocol::messages::{
    ConnectionType, ControlTrack, DEFAULT_SESSION_NAME, LaunchSteamVrRequest, SessionActionType,
    SessionParam, SetStreamingSessionParamResponse, StartSteamVrStreamingRequest, TrackDirection,
    TransportParam, VR_EYE_TRACK_LEFT, VR_EYE_TRACK_RIGHT, VideoCodecKind, VideoTrack,
};
use pico_protocol::tracking::{
    BinocularGazeData, DevicePoseEvent, EYE_COMBINED_TRACKED, EYE_STATUS_FULL_TRACKED,
    EyeGazeData2D, EyeTrackingDataEvent, EyeTrackingDataKhr, SessionControlEvent,
    TrackedDevicePose, TrackedDeviceType, WireQuatf, WireVec3f, encode_session_control_mux_frame,
};
use tokio::sync::oneshot;

// =============================================================================
// 测试 2：真实 GPU 双目 VR 默认 H.264 出画（Ch 0x05 左眼 + Ch 0x07 右眼）、60B 包头 -q/注视点/HMD 时钟与退出切回桌面
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_real_gpu_vr_stereo_channels_60b_header_neg_q_idr_and_exit_to_desktop_e2e() {
    let _gpu_guard = M2B_GPU_LOCK.lock().await;
    assert_eq!(
        VrStereoEncodeConfig::default().preferred_codec,
        VideoCodecProfile::H264,
        "VR 双目默认首选编码格式必须对齐 S10/S10b 实测为 H.264 / AVC"
    );
    let probe_ctx = match VulkanGpuContext::new_default() {
        Ok(ctx) => ctx,
        Err(err) => {
            eprintln!("[skip] 无可用 Vulkan GPU: {err}");
            return;
        }
    };
    if !probe_ctx.supports_vulkan_video_h264() || !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 当前环境缺少 Vulkan Video H.264 编码或 ffmpeg");
        return;
    }
    let gpu_uuid = probe_ctx.device_uuid();
    drop(probe_ctx);

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = build_isolated_agent_config(&tmp, "vr-stereo");
    cfg.vr_encode_config = VrStereoEncodeConfig {
        src_eye_width: 640,
        src_eye_height: 640,
        scaling_mode: VrEncodeScalingMode::LinearDirect,
        total_bitrate_mbps: 40,
        ..VrStereoEncodeConfig::default()
    };
    let openxr_sock = cfg.runtime_paths.openxr_socket();
    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;

    // 1) LaunchSteamVRRequest -> LaunchSteamVRResponse(tag 201) + UpdateSteamVRStateEvent(2)
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::LaunchSteamVrRequest(
        LaunchSteamVrRequest {
            request_id: "vr-launch-1".to_owned(),
        },
    )))
    .await;
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::LaunchSteamVrResponse(r)) => {
            assert_eq!(r.request_id, "vr-launch-1");
            assert_eq!(r.result.unwrap().result_code, 0);
        }
        other => panic!("期望 LaunchSteamVrResponse, 实际: {other:?}"),
    }
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev)) => {
            assert_eq!(ev.steamvr_state, 2);
        }
        other => panic!("期望 UpdateSteamVRStateEvent(2), 实际: {other:?}"),
    }

    // 2) StartSteamVRStreamingRequest -> VR 态 SetStreamingSessionParamRequest(2) + StartSteamVRStreamingResponse + State(3)
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "vr-start-1".to_owned(),
        }),
    ))
    .await;

    let mut vr_session_req = None;
    let mut got_vr_start_resp = false;
    let mut got_vr_state_3 = false;
    while !(vr_session_req.is_some() && got_vr_start_resp && got_vr_state_3) {
        match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
                assert_eq!(r.action_type, SessionActionType::SteamVr.as_i32());
                vr_session_req = Some(*r);
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::StartSteamVrStreamingResponse(r)) => {
                assert_eq!(r.result.unwrap().result_code, 0);
                got_vr_start_resp = true;
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                if ev.steamvr_state == 3 =>
            {
                got_vr_state_3 = true;
            }
            _ => {}
        }
    }
    let vr_req = vr_session_req.unwrap();
    assert!(
        vr_req.config_json.contains("\"avc\""),
        "VR 默认会话配置 JSON 应通告 avc 编码: {}",
        vr_req.config_json
    );
    let vr_sp = vr_req.session_param.as_ref().unwrap();
    assert_eq!(vr_sp.video_tracks.len(), 2);
    assert_eq!(vr_sp.video_tracks[0].display_or_eye_name, VR_EYE_TRACK_LEFT);
    assert_eq!(
        vr_sp.video_tracks[1].display_or_eye_name,
        VR_EYE_TRACK_RIGHT
    );
    assert_eq!(
        vr_sp.video_tracks[0].codec_param.as_ref().unwrap().codec,
        VideoCodecKind::Avc.as_i32(),
        "VR 左眼默认编码必须为 H.264 / AVC (codec=1)"
    );
    assert_eq!(
        vr_sp.video_tracks[1].codec_param.as_ref().unwrap().codec,
        VideoCodecKind::Avc.as_i32(),
        "VR 右眼默认编码必须为 H.264 / AVC (codec=1)"
    );

    // 3) 头显回复 VR SetStreamingSessionParamResponse：左眼 ch=5，右眼 ch=7，控制 ch=6
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: vr_req.request_id.clone(),
                action_type: SessionActionType::SteamVr.as_i32(),
                session_param: Some(SessionParam {
                    session_id: vr_sp.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: Vec::new(),
                    video_tracks: vec![
                        VideoTrack {
                            track_id: vr_sp.video_tracks[0].track_id.clone(),
                            display_or_eye_name: VR_EYE_TRACK_LEFT.to_owned(),
                            codec_param: vr_sp.video_tracks[0].codec_param.clone(),
                            transport: Some(TransportParam {
                                connection_type: ConnectionType::Tcp.as_i32(),
                                direction: TrackDirection::Recv.as_i32(),
                                channel_id: 5,
                            }),
                            framing: vr_sp.video_tracks[0].framing.clone(),
                            src_width: 640,
                            src_height: 640,
                            display_width: 640,
                            display_height: 640,
                        },
                        VideoTrack {
                            track_id: vr_sp.video_tracks[1].track_id.clone(),
                            display_or_eye_name: VR_EYE_TRACK_RIGHT.to_owned(),
                            codec_param: vr_sp.video_tracks[1].codec_param.clone(),
                            transport: Some(TransportParam {
                                connection_type: ConnectionType::Tcp.as_i32(),
                                direction: TrackDirection::Recv.as_i32(),
                                channel_id: 7,
                            }),
                            framing: vr_sp.video_tracks[1].framing.clone(),
                            src_width: 640,
                            src_height: 640,
                            display_width: 640,
                            display_height: 640,
                        },
                    ],
                    control_track: Some(ControlTrack {
                        track_id: vr_sp.control_track.as_ref().unwrap().track_id.clone(),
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

    // 4) 头显在 Ch 0x04 上送头显单调时钟时间戳与逐眼注视点
    const HMD_TS_NS: u64 = 106_739_308_632_249;
    let render_q = [0.1050_f32, 0.3606_f32, -0.0846_f32, 0.9229_f32];
    let q_norm = (render_q.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>()).sqrt() as f32;
    let render_q = [
        render_q[0] / q_norm,
        render_q[1] / q_norm,
        render_q[2] / q_norm,
        render_q[3] / q_norm,
    ];
    let render_pos = [0.0174_f32, 1.2349_f32, 0.1400_f32];

    let pose_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::DevicePose(DevicePoseEvent {
            poses: vec![TrackedDevicePose {
                device_type: TrackedDeviceType::HmdPrimary.as_i32(),
                sub_index: 0,
                is_valid: true,
                timestamp_ns: HMD_TS_NS,
                position_m: Some(WireVec3f {
                    x: render_pos[0],
                    y: render_pos[1],
                    z: render_pos[2],
                }),
                orientation_xyzw: Some(WireQuatf {
                    qx: render_q[0],
                    qy: render_q[1],
                    qz: render_q[2],
                    qw: render_q[3],
                }),
                linear: None,
                angular: None,
                location_flags: 0,
            }],
        }),
    )
    .unwrap();
    let eye_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::EyeTrackingData(Box::new(EyeTrackingDataEvent {
            timestamp_ns: HMD_TS_NS,
            et_khr_available: true,
            et_khr: Some(EyeTrackingDataKhr {
                position_m: Some(WireVec3f {
                    x: render_pos[0],
                    y: render_pos[1],
                    z: render_pos[2],
                }),
                orientation_xyzw: Some(WireQuatf {
                    qx: render_q[0],
                    qy: render_q[1],
                    qz: render_q[2],
                    qw: render_q[3],
                }),
            }),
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
                combined_gaze_origin_m: Some(WireVec3f::default()),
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
                left_eye_openness: 1.0,
                right_eye_openness: 1.0,
                left_pupil_diameter_mm: 3.5,
                right_pupil_diameter_mm: 3.5,
                reserved_14: Vec::new(),
                reserved_15: Vec::new(),
                legacy_lhs_gaze_dir: None,
                legacy_gaze_valid: false,
                left_pupil_sensor_uv: None,
                right_pupil_sensor_uv: None,
            }),
            eye_gaze_2d: Some(EyeGazeData2D {
                left_gaze_x: 0.12,
                left_gaze_y: -0.05,
                right_gaze_x: -0.08,
                right_gaze_y: 0.04,
            }),
        })),
    )
    .unwrap();
    hmd.send_raw(&pose_mux).await;
    hmd.send_raw(&eye_mux).await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 5) 真实 OpenXR Render IPC 客户端分配双目 Vulkan Swapchain 并提交 6 帧双目渲染帧
    let submit_done = Arc::new(AtomicBool::new(false));
    let submit_flag = Arc::clone(&submit_done);
    let submit_task = tokio::task::spawn_blocking(move || {
        let std_sock =
            std::os::unix::net::UnixStream::connect(&openxr_sock).expect("连接 openxr.sock 失败");
        let mut client = RenderIpcClient::new(std_sock);
        let (_hs_ok, _shm_fds) = client
            .call(
                &RenderHandshakeRequest {
                    client_version: IpcVersion::CURRENT,
                    application_name: "m2b-vr-client".to_owned(),
                    attach_client_token: None,
                },
                &[],
            )
            .expect("RenderHandshake 失败");
        let (sess_ok, _) = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: gpu_uuid,
                },
                &[],
            )
            .expect("CreateSession 失败");
        let (left_sc, _left_fds) = client
            .call(
                &CreateSwapchainRequest {
                    session_id: sess_ok.session_id,
                    width: 640,
                    height: 640,
                    format: vk::Format::R8G8B8A8_UNORM.as_raw() as u32,
                    sample_count: 1,
                    array_size: 1,
                    usage_flags: 0x10,
                },
                &[],
            )
            .expect("创建左眼 Vulkan Swapchain 失败");
        let (right_sc, _right_fds) = client
            .call(
                &CreateSwapchainRequest {
                    session_id: sess_ok.session_id,
                    width: 640,
                    height: 640,
                    format: vk::Format::R8G8B8A8_UNORM.as_raw() as u32,
                    sample_count: 1,
                    array_size: 1,
                    usage_flags: 0x10,
                },
                &[],
            )
            .expect("创建右眼 Vulkan Swapchain 失败");

        for frame_i in 0..6u32 {
            let (wf, _) = client
                .call(
                    &WaitFrameRequest {
                        session_id: sess_ok.session_id,
                    },
                    &[],
                )
                .unwrap();
            client
                .call(
                    &BeginFrameRequest {
                        session_id: sess_ok.session_id,
                    },
                    &[],
                )
                .unwrap();

            for sc_id in [left_sc.swapchain_id, right_sc.swapchain_id] {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if client
                        .call(
                            &AcquireSwapchainImageRequest {
                                session_id: sess_ok.session_id,
                                swapchain_id: sc_id,
                            },
                            &[],
                        )
                        .is_ok()
                    {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "等待 Swapchain 槽位归还超时 (frame={frame_i})"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                client
                    .call(
                        &WaitSwapchainImageRequest {
                            session_id: sess_ok.session_id,
                            swapchain_id: sc_id,
                            timeout_ns: 1_000_000_000,
                        },
                        &[],
                    )
                    .unwrap();
                client
                    .call(
                        &ReleaseSwapchainImageRequest {
                            session_id: sess_ok.session_id,
                            swapchain_id: sc_id,
                        },
                        &[],
                    )
                    .unwrap();
            }

            let left_pos = [render_pos[0] - 0.0315, render_pos[1], render_pos[2]];
            let right_pos = [render_pos[0] + 0.0315, render_pos[1], render_pos[2]];
            client
                .call(
                    &EndFrameRequest {
                        session_id: sess_ok.session_id,
                        display_time: wf.predicted_display_time,
                        layers: vec![ProjectionLayerDesc {
                            views: vec![
                                ProjectionViewDesc {
                                    sub_image: SwapchainSubImageRect {
                                        swapchain_id: left_sc.swapchain_id,
                                        array_index: 0,
                                        x: 0,
                                        y: 0,
                                        width: 640,
                                        height: 640,
                                    },
                                    orientation_xyzw: render_q,
                                    position_xyz: left_pos,
                                    fov_radians: [-0.916_273, 0.741_740, 0.752_371, -0.752_371],
                                },
                                ProjectionViewDesc {
                                    sub_image: SwapchainSubImageRect {
                                        swapchain_id: right_sc.swapchain_id,
                                        array_index: 0,
                                        x: 0,
                                        y: 0,
                                        width: 640,
                                        height: 640,
                                    },
                                    orientation_xyzw: render_q,
                                    position_xyz: right_pos,
                                    fov_radians: [-0.741_740, 0.916_273, 0.752_371, -0.752_371],
                                },
                            ],
                            render_head_pose: None,
                        }],
                        sync: FrameSyncDesc::default(),
                    },
                    &[],
                )
                .expect("EndFrame 失败");
            if frame_i + 1 < 6 {
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        submit_flag.store(true, Ordering::Release);
    });

    // 6) 在头显端接收左眼 Ch 0x05 与右眼 Ch 0x07 独立码流并逐字段校验 60B 包头，
    //    同时验证最后一个 OpenXR 会话断开（1 -> 0）自动触发的拆轨 Transition(0) + UpdateSteamVRStateEvent(1)
    //    严格在全部 6 对左右眼尾帧排空之后才到达头显，且 Transition 之后不再出现任何陈旧 0x05/0x07 视频帧
    let mut left_bs = Vec::<u8>::new();
    let mut right_bs = Vec::<u8>::new();
    let mut left_headers = Vec::<VideoFrameHeader>::new();
    let mut right_headers = Vec::<VideoFrameHeader>::new();
    let mut right_idr_requested = false;
    let mut saw_right_on_demand_idr = false;
    let mut got_auto_exit_tr = false;
    let mut got_auto_exit_state_1 = false;

    let vr_deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < vr_deadline
        && (left_headers.len() < 6
            || right_headers.len() < 6
            || !got_auto_exit_tr
            || !got_auto_exit_state_1)
    {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            assert!(
                !got_auto_exit_tr,
                "收到拆轨 Transition 之后绝不能再出现陈旧左眼 Ch 0x05 视频帧"
            );
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            assert_eq!(&bs[0..4], &ANNEX_B_START_CODE_4);
            left_headers.push(hdr);
            left_bs.extend_from_slice(bs);
        } else if f.channel == 0x07 {
            assert!(
                !got_auto_exit_tr,
                "收到拆轨 Transition 之后绝不能再出现陈旧右眼 Ch 0x07 视频帧"
            );
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            assert_eq!(&bs[0..4], &ANNEX_B_START_CODE_4);
            if right_idr_requested && contains_h264_idr_nal(bs) && hdr.frame_index > 0 {
                saw_right_on_demand_idr = true;
            }
            right_headers.push(hdr);
            right_bs.extend_from_slice(bs);
            // 收到第 2 帧后仅对右眼反馈通道 Ch 0x06 发送 0xbd 0x01 按需 IDR
            if right_headers.len() == 2 && !right_idr_requested {
                right_idr_requested = true;
                let idr_right = encode_idr_request_mux_frame(0x06).unwrap();
                hmd.send_raw(&idr_right).await;
            }
        } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(env) = decode_ch1_event(&f.payload)
        {
            match env {
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                    if r.action_type == SessionActionType::Transition.as_i32() =>
                {
                    assert_eq!(
                        left_headers.len(),
                        6,
                        "拆轨 Transition 必须在全部 6 帧左眼尾帧之后到达"
                    );
                    assert_eq!(
                        right_headers.len(),
                        6,
                        "拆轨 Transition 必须在全部 6 帧右眼尾帧之后到达"
                    );
                    assert!(r.session_param.unwrap().video_tracks.is_empty());
                    got_auto_exit_tr = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                    if ev.steamvr_state == 1 =>
                {
                    assert!(
                        got_auto_exit_tr,
                        "UpdateSteamVRStateEvent(1) 必须排在拆轨 Transition 之后到达"
                    );
                    got_auto_exit_state_1 = true;
                }
                _ => {}
            }
        }
    }
    submit_task.await.unwrap();
    assert!(submit_done.load(Ordering::Acquire));
    assert_eq!(left_headers.len(), 6);
    assert_eq!(right_headers.len(), 6);
    assert!(got_auto_exit_tr && got_auto_exit_state_1);
    assert!(
        saw_right_on_demand_idr,
        "对右眼反馈通道 Ch 0x06 发 0xbd 0x01 后右眼必须输出按需 IDR"
    );

    for idx in 0..6 {
        let lh = left_headers[idx];
        let rh = right_headers[idx];
        assert_eq!(lh.frame_index, idx as u32);
        assert_eq!(rh.frame_index, idx as u32);
        assert_eq!(lh.timestamp_ns, HMD_TS_NS);
        assert_eq!(rh.timestamp_ns, HMD_TS_NS);
        for c in 0..4 {
            assert!(
                (lh.pose_quat_xyzw[c] - render_q[c]).abs() < 1e-4,
                "左眼 60B 包头必须按官方契约原样回填正号渲染四元数 +q"
            );
            assert!(
                (rh.pose_quat_xyzw[c] - render_q[c]).abs() < 1e-4,
                "右眼 60B 包头必须按官方契约原样回填正号渲染四元数 +q"
            );
        }
        for c in 0..3 {
            assert!((lh.pose_pos_xyz[c] - render_pos[c]).abs() < 1e-4);
            assert!((rh.pose_pos_xyz[c] - render_pos[c]).abs() < 1e-4);
        }
        // M4：左右眼独立注视中心按 EyeGazeData2D NDC -> SetGazePoint 公式映射，并在编码准备处按单眼 render_dim=640 唯一一次网格对齐
        let expected_left_uv = [
            pico_protocol::media::snap_foveation_uv_for_render_dim(
                1.5 * (0.5 * (0.12 + 1.0)) - 0.25,
                640,
            ),
            pico_protocol::media::snap_foveation_uv_for_render_dim(
                1.5 * (0.5 * (1.0 - (-0.05))) - 0.25,
                640,
            ),
        ];
        let expected_right_uv = [
            pico_protocol::media::snap_foveation_uv_for_render_dim(
                1.5 * (0.5 * (-0.08 + 1.0)) - 0.25,
                640,
            ),
            pico_protocol::media::snap_foveation_uv_for_render_dim(
                1.5 * (0.5 * (1.0 - 0.04)) - 0.25,
                640,
            ),
        ];
        assert_eq!(lh.foveation_uv, expected_left_uv);
        assert_eq!(rh.foveation_uv, expected_right_uv);
        assert_ne!(lh.foveation_uv, rh.foveation_uv);
    }

    // 7) 外部 ffprobe + ffmpeg 验证左右眼独立 H.264 码流均零错误完整解码
    verify_bitstream_with_ffprobe_and_ffmpeg(&left_bs, "h264", "h264", 640, 640, 6);
    verify_bitstream_with_ffprobe_and_ffmpeg(&right_bs, "h264", "h264", 640, 640, 6);

    // 8) 优雅退出 VR 切回桌面：验证过渡态 SetStreamingSessionParamRequest(0) + UpdateSteamVRStateEvent(1)
    let (exit_tx, exit_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::ExitVrStreamingToDesktop(exit_tx))
        .await
        .unwrap();
    exit_rx.await.unwrap().unwrap();

    let mut got_exit_tr = false;
    let mut got_exit_state_1 = false;
    while !(got_exit_tr && got_exit_state_1) {
        match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
                assert_eq!(r.action_type, SessionActionType::Transition.as_i32());
                assert!(r.session_param.unwrap().video_tracks.is_empty());
                got_exit_tr = true;
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                if ev.steamvr_state == 1 =>
            {
                got_exit_state_1 = true;
            }
            _ => {}
        }
    }

    agent.shutdown().await;
}
