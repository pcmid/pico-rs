use std::os::unix::io::AsFd as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::bitstream_and_openxr_helpers::*;
use crate::harness::*;
use bytes::BytesMut;
use pico_agent::runtime::{RuntimeControlCommand, start_agent_runtime};
use pico_ipc::control::{
    ActiveStreamingMode, ControlClientMessage, ControlHandshake, ControlServerMessage,
    DiagnosticFrame, DiagnosticLogLevel,
};
use pico_ipc::shm::TrackingShmReader;
use pico_ipc::version::IpcVersion;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::media::{
    PUPB_REQUEST_MTU_LEN, PUPB_REQUEST_SMALL_LEN, UdpProbeRequest, UdpProbeResponse,
};
use pico_protocol::messages::{
    ConnectionType, ControlTrack, DEFAULT_SESSION_NAME, LaunchSteamVrRequest, SessionActionType,
    SessionParam, SetStreamingSessionParamResponse, StartSteamVrStreamingRequest, TrackDirection,
    TransportParam, UdpProbeParam,
};
use pico_protocol::tracking::{
    BinocularGazeData, DevicePoseEvent, EYE_COMBINED_TRACKED, EYE_STATUS_FULL_TRACKED, EyeFov,
    EyeTrackingDataEvent, EyeTrackingDataKhr, FacialSimulationDataEvent, FovChangedEvent,
    HAND_JOINT_COUNT, HandJoint, HandJointLocationsEvent, HandPosef, IpdChangedEvent,
    PICO_BLEND_SHAPE_COUNT, PICO_VISEME_COUNT, PicoBlendShapeIndex, SessionControlEvent,
    SingleHandData, SyncManagerStatsEvent, TrackedDevicePose, TrackedDeviceType,
    UpdateLocalSpaceHeightEvent, ViewLocationsEvent, WireQuatf, WireVec3f,
    encode_session_control_mux_frame,
};
use tokio::net::{UdpSocket, UnixStream};
use tokio::sync::oneshot;

// =============================================================================
// 测试 3："PUPB" UDP 探针 + 90 Hz 追踪/光学/手势/面捕 -> PICOTRK2 -> libopenxr_pico.so -> pico-gui 全链路
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_pupb_udp_probe_and_90hz_tracking_to_picotrk2_openxr_and_gui_e2e() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = build_isolated_agent_config(&tmp, "tracking-openxr-gui");
    let runtime_dir = cfg.runtime_paths.base_dir().to_path_buf();
    let gui_sock_path = cfg.runtime_paths.gui_socket();
    let agent = start_agent_runtime(cfg).await.unwrap();

    // 1) 连接模拟 GUI 控制面客户端 (gui.sock)
    let mut gui_stream = UnixStream::connect(&gui_sock_path).await.unwrap();
    let mut gui_buf = BytesMut::with_capacity(16 * 1024);
    write_gui_frame(
        &mut gui_stream,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }),
    )
    .await;
    match read_gui_frame(&mut gui_stream, &mut gui_buf).await {
        ControlServerMessage::HandshakeAck(_) => {}
        other => panic!("期望 HandshakeAck, 实际: {other:?}"),
    }

    // 2) 连接模拟头显并进入 VR 会话以激活 "PUPB" UDP 探针（含 64B 与 1200B MTU 探针）和 Ch 0x04 追踪通道
    let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::LaunchSteamVrRequest(
        LaunchSteamVrRequest {
            request_id: "trk-vr-launch-1".to_owned(),
        },
    )))
    .await;
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "trk-vr-1".to_owned(),
        }),
    ))
    .await;
    let vr_req = loop {
        if let Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) =
            hmd.recv_next_ch1().await
        {
            break *r;
        }
    };
    let vr_sp = vr_req.session_param.as_ref().unwrap();
    let pc_udp = vr_sp.udp_probe.as_ref().unwrap();
    let probe_session_id = pc_udp.probe_session_id;

    // 启动模拟头显 UDP "PUPB" 应答端：验证 64B & 1200B 请求，并故意丢弃 seq==2 验证丢包率计算
    let hmd_udp_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let hmd_udp_port = hmd_udp_sock.local_addr().unwrap().port();
    let udp_stop = Arc::new(AtomicBool::new(false));
    let udp_stop_bg = Arc::clone(&udp_stop);
    let saw_64b_probe = Arc::new(AtomicBool::new(false));
    let saw_1200b_probe = Arc::new(AtomicBool::new(false));
    let saw_64b_bg = Arc::clone(&saw_64b_probe);
    let saw_1200b_bg = Arc::clone(&saw_1200b_probe);

    let udp_task = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut rx_pkts: u32 = 0;
        let mut rx_bytes: u64 = 0;
        while !udp_stop_bg.load(Ordering::Acquire) {
            let Ok(Ok((n, from))) =
                tokio::time::timeout(Duration::from_millis(50), hmd_udp_sock.recv_from(&mut buf))
                    .await
            else {
                continue;
            };
            let Ok(req) = UdpProbeRequest::decode(&buf[..n]) else {
                continue;
            };
            if req.probe_session_id != probe_session_id {
                continue;
            }
            if n == PUPB_REQUEST_SMALL_LEN {
                saw_64b_bg.store(true, Ordering::Release);
            } else if n == PUPB_REQUEST_MTU_LEN {
                saw_1200b_bg.store(true, Ordering::Release);
            }
            // 故意丢弃第 2 包以验证下行丢包率 1 - Δrx_pkts / Δseq > 0
            if req.seq == 2 {
                continue;
            }
            rx_pkts += 1;
            rx_bytes += n as u64;
            tokio::time::sleep(Duration::from_millis(2)).await;
            let resp = UdpProbeResponse {
                probe_session_id,
                echo_seq: req.seq,
                echo_pc_send_ts_ms: req.pc_send_ts_ms,
                rx_cumulative_bytes: rx_bytes,
                rx_cumulative_pkts: rx_pkts,
            };
            let _ = hmd_udp_sock.send_to(&resp.encode(), from).await;
        }
    });

    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: vr_req.request_id.clone(),
                action_type: SessionActionType::SteamVr.as_i32(),
                session_param: Some(SessionParam {
                    session_id: vr_sp.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: Vec::new(),
                    video_tracks: Vec::new(),
                    control_track: Some(ControlTrack {
                        track_id: vr_sp.control_track.as_ref().unwrap().track_id.clone(),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Duplex.as_i32(),
                            channel_id: 6,
                        }),
                    }),
                    udp_probe: Some(UdpProbeParam {
                        port: u32::from(hmd_udp_port),
                        probe_session_id,
                        mode_or_version: 1,
                    }),
                }),
            },
        )),
    ))
    .await;

    // 3) 在 Ch 0x04 上发送全套动态光学 + SyncManagerStats(fixed64 90Hz) + 90Hz 位姿/眼追/26关节手势/52维面捕
    let fov_rad_l = [-0.916_273_f32, 0.741_741, 0.752_371, -0.752_371];
    let fov_rad_r = [-0.741_741_f32, 0.916_273, 0.752_371, -0.752_371];
    let ipd_m = 0.0629_f32;
    let hmd_pos = [0.25_f32, 1.54, -0.30];
    let hmd_q = [0.0_f32, 0.0, 0.0, 1.0];
    let hmd_ts_ns = 106_739_500_000_000_u64;

    let local_floor_height = 1.22_f32;
    let optical_events = vec![
        SessionControlEvent::UpdateLocalSpaceHeight(UpdateLocalSpaceHeightEvent {
            floor_height_meters: local_floor_height,
        }),
        SessionControlEvent::FovChanged(FovChangedEvent {
            eye_fovs: vec![
                EyeFov {
                    eye_id: 1,
                    angle_left: fov_rad_l[0],
                    angle_right: fov_rad_l[1],
                    angle_up: fov_rad_l[2],
                    angle_down: fov_rad_l[3],
                },
                EyeFov {
                    eye_id: 2,
                    angle_left: fov_rad_r[0],
                    angle_right: fov_rad_r[1],
                    angle_up: fov_rad_r[2],
                    angle_down: fov_rad_r[3],
                },
            ],
        }),
        SessionControlEvent::IpdChanged(IpdChangedEvent { ipd_meters: ipd_m }),
        SessionControlEvent::ViewLocations(ViewLocationsEvent {
            views: vec![
                TrackedDevicePose {
                    device_type: TrackedDeviceType::EyeView.as_i32(),
                    sub_index: 1,
                    is_valid: true,
                    timestamp_ns: hmd_ts_ns,
                    position_m: Some(WireVec3f {
                        x: -0.031_45,
                        y: 0.002,
                        z: -0.015,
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
                    timestamp_ns: hmd_ts_ns,
                    position_m: Some(WireVec3f {
                        x: 0.031_45,
                        y: 0.002,
                        z: -0.015,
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
            event_timestamp_ns: hmd_ts_ns,
        }),
        SessionControlEvent::SyncManagerStats(SyncManagerStatsEvent {
            hmd_vsync_timestamp_ns: hmd_ts_ns,
            estimated_refresh_hz: 90.0,
            vsync_phase_or_interval_ns: 11_111_111,
        }),
    ];
    for ev in optical_events {
        let mux = encode_session_control_mux_frame(0x04, &ev).unwrap();
        hmd.send_raw(&mux).await;
    }

    // 连续发 10 帧 90 Hz (~11.1ms 间隔) HMD 位姿
    for i in 0..10u64 {
        let mux = encode_session_control_mux_frame(
            0x04,
            &SessionControlEvent::DevicePose(DevicePoseEvent {
                poses: vec![TrackedDevicePose {
                    device_type: TrackedDeviceType::HmdPrimary.as_i32(),
                    sub_index: 0,
                    is_valid: true,
                    timestamp_ns: hmd_ts_ns + i * 11_111_111,
                    position_m: Some(WireVec3f {
                        x: hmd_pos[0],
                        y: hmd_pos[1],
                        z: hmd_pos[2],
                    }),
                    orientation_xyzw: Some(WireQuatf {
                        qx: hmd_q[0],
                        qy: hmd_q[1],
                        qz: hmd_q[2],
                        qw: hmd_q[3],
                    }),
                    linear: None,
                    angular: None,
                    location_flags: 0,
                }],
            }),
        )
        .unwrap();
        hmd.send_raw(&mux).await;
        tokio::time::sleep(Duration::from_millis(11)).await;
    }

    // 发送眼追（含左眼 NaN 瞳孔防护）、26 关节左手（反向 HandPosef）、52 维非字母序面捕
    let eye_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::EyeTrackingData(Box::new(EyeTrackingDataEvent {
            timestamp_ns: hmd_ts_ns + 111_111_110,
            et_khr_available: true,
            et_khr: Some(EyeTrackingDataKhr {
                position_m: Some(WireVec3f {
                    x: hmd_pos[0],
                    y: hmd_pos[1],
                    z: hmd_pos[2],
                }),
                orientation_xyzw: Some(WireQuatf {
                    qx: 0.0,
                    qy: 0.0,
                    qz: 0.0,
                    qw: 1.0,
                }),
            }),
            eye_tracking_active: true,
            binocular_gaze_data: Some(BinocularGazeData {
                left_eye_status_mask: EYE_STATUS_FULL_TRACKED,
                right_eye_status_mask: EYE_STATUS_FULL_TRACKED,
                combined_status_mask: EYE_COMBINED_TRACKED,
                left_gaze_origin_m: Some(WireVec3f::default()),
                right_gaze_origin_m: Some(WireVec3f::default()),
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
                left_eye_openness: 0.95,
                right_eye_openness: 0.96,
                left_pupil_diameter_mm: f32::NAN,
                right_pupil_diameter_mm: 3.7,
                reserved_14: Vec::new(),
                reserved_15: Vec::new(),
                legacy_lhs_gaze_dir: None,
                legacy_gaze_valid: false,
                left_pupil_sensor_uv: None,
                right_pupil_sensor_uv: None,
            }),
            eye_gaze_2d: None,
        })),
    )
    .unwrap();
    hmd.send_raw(&eye_mux).await;

    let mut left_joints = Vec::with_capacity(HAND_JOINT_COUNT);
    for j in 0..HAND_JOINT_COUNT {
        left_joints.push(HandJoint {
            location_flags: 0x0F,
            pose: Some(HandPosef {
                orientation_xyzw: Some(WireQuatf {
                    qx: 0.0,
                    qy: 0.0,
                    qz: 0.0,
                    qw: 1.0,
                }),
                position_m: Some(WireVec3f {
                    x: -0.20 + j as f32 * 0.005,
                    y: 1.15,
                    z: -0.35,
                }),
            }),
            radius_m: 0.015,
        });
    }
    let hand_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::HandJointLocations(HandJointLocationsEvent {
            hands: vec![SingleHandData {
                is_active: 1,
                joint_locations: left_joints,
                joint_velocities: Vec::new(),
                aim_state: None,
                interaction_state: None,
                hand_id: 1,
                timestamp_ns: hmd_ts_ns + 111_111_110,
            }],
        }),
    )
    .unwrap();
    hmd.send_raw(&hand_mux).await;

    let mut expr = vec![0.0_f32; PICO_BLEND_SHAPE_COUNT];
    expr[PicoBlendShapeIndex::JawOpen.index()] = 0.85;
    expr[PicoBlendShapeIndex::EyeBlinkL.index()] = 0.92;
    expr[PicoBlendShapeIndex::EyeBlinkR.index()] = 0.94;
    let face_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::FacialSimulationData(FacialSimulationDataEvent {
            tracking_mode: 1,
            upper_face_valid: 1,
            lower_face_valid: 1,
            expression_weights_52: expr,
            lipsync_viseme_weights_20: vec![0.0_f32; PICO_VISEME_COUNT],
            timestamp_ns: hmd_ts_ns + 111_111_110,
        }),
    )
    .unwrap();
    hmd.send_raw(&face_mux).await;

    // 等待至少 4 轮 UDP 探针（覆盖 64B 与 1200B MTU 探针及丢包回报）
    let probe_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < probe_deadline {
        if saw_64b_probe.load(Ordering::Acquire) && saw_1200b_probe.load(Ordering::Acquire) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        saw_64b_probe.load(Ordering::Acquire),
        "应收到 64B PUPB 请求"
    );
    assert!(
        saw_1200b_probe.load(Ordering::Acquire),
        "VR 模式下应收到 1200B MTU PUPB 请求"
    );

    // 触发一次追踪遥测快照刷新并校验 PICOTRK2 SHM
    agent
        .control_tx
        .send(RuntimeControlCommand::PublishTrackingTelemetryNow)
        .await
        .unwrap();
    let (rev_tx, rev_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::PublishSnapshotNow(rev_tx))
        .await
        .unwrap();
    let _ = rev_rx.await.unwrap();

    // 4) 校验 PICOTRK2 共享内存直接内容（52 维面捕、IPD、头显时间戳）
    let ro_fd = agent.shm_writer.export_readonly_fd().unwrap();
    let shm_reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();
    let shm_pose = shm_reader
        .read_latest_pose()
        .expect("PICOTRK2 应已有有效位姿");
    assert_eq!(shm_pose.facial.active, 1);
    assert!((shm_pose.facial.weights[7] - 0.85).abs() < 1e-5);
    assert!((shm_pose.facial.weights[28] - 0.92).abs() < 1e-5);
    assert!((shm_pose.facial.weights[38] - 0.94).abs() < 1e-5);
    assert_eq!(shm_pose.headset_timestamp_ns, hmd_ts_ns + 9 * 11_111_111);
    let shm_opt = shm_reader
        .read_optical_config()
        .expect("PICOTRK2 应已有动态光学槽");
    assert!((shm_opt.ipd_meters - ipd_m).abs() < 1e-6);
    assert!((shm_opt.floor_height_meters - local_floor_height).abs() < 1e-6);

    // 5) 加载真实编译的 libopenxr_pico.so 通过标准 OpenXR C ABI 验证 XrFovf 弧度、双目视图偏移、HMD 6DoF 与 26 关节手势
    let oxr_rt_dir = runtime_dir.clone();
    tokio::task::spawn_blocking(move || {
        verify_openxr_cdylib_tracking_abi(
            oxr_rt_dir,
            hmd_pos,
            local_floor_height,
            fov_rad_l,
            fov_rad_r,
        );
    })
    .await
    .unwrap();

    // 6) 校验 pico-gui 收到的 DaemonStateView 与诊断流包含活跃出画模式、UDP RTT/丢包、追踪频率及手势/眼追/面捕状态
    let mut saw_udp_stats_in_gui = false;
    let mut saw_tracking_in_gui = false;
    let gui_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < gui_deadline && !(saw_udp_stats_in_gui && saw_tracking_in_gui) {
        let msg = read_gui_frame(&mut gui_stream, &mut gui_buf).await;
        match msg {
            ControlServerMessage::StateSnapshot(snap) => {
                if snap.streaming_telemetry.mode == ActiveStreamingMode::VrStereo
                    && snap.streaming_telemetry.udp_probe_active
                    && snap.streaming_telemetry.udp_probe_rtt_us > 0
                    && snap.streaming_telemetry.udp_probe_loss_ratio > 0.0
                {
                    saw_udp_stats_in_gui = true;
                }
                if snap.tracking_telemetry.tracking_hz > 10.0
                    && snap.tracking_telemetry.hand_tracking_active
                    && snap.tracking_telemetry.eye_tracking_active
                    && snap.tracking_telemetry.face_tracking_active
                {
                    saw_tracking_in_gui = true;
                }
            }
            ControlServerMessage::Diagnostic(DiagnosticFrame::StreamingTelemetry {
                telemetry,
                ..
            }) if telemetry.mode == ActiveStreamingMode::VrStereo
                && telemetry.udp_probe_active
                && telemetry.udp_probe_rtt_us > 0
                && telemetry.udp_probe_loss_ratio > 0.0 =>
            {
                saw_udp_stats_in_gui = true;
            }
            ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
                telemetry,
                ..
            }) if telemetry.tracking_hz > 10.0
                && telemetry.hand_tracking_active
                && telemetry.eye_tracking_active
                && telemetry.face_tracking_active =>
            {
                saw_tracking_in_gui = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_udp_stats_in_gui,
        "pico-gui 控制面应收到 VR 出画模式、非零 UDP RTT 与丢包率"
    );
    assert!(
        saw_tracking_in_gui,
        "pico-gui 控制面应收到 90Hz 追踪频率及手势/眼追/面捕活跃状态"
    );

    udp_stop.store(true, Ordering::Release);
    let _ = udp_task.await;
    agent.shutdown().await;
}
