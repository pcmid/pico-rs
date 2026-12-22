use std::sync::Arc;
use std::time::Duration;

use pico_ipc::control::ActiveStreamingMode;
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{
    ConnectionType, SessionActionType, SetStreamingSessionParamResponse,
};

use super::super::*;
use super::harness::{
    DAEMON_CORE_GPU_LOCK, PchTestHarness, SharedTestAudioBackend, drain_outbound_ch1_envelopes,
    setup_authorized_core_for_pch_test, wait_outbound_ch1_envelopes_matching,
};
use crate::connection_slot::{AuthorizedSession, ConnectionSlot};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vr_worker_full_queue_never_falls_back_to_default_openxr_frame_drainer() {
    use std::os::fd::FromRawFd;
    use std::os::unix::io::OwnedFd;

    use pico_ipc::render::{
        AcquireSwapchainImageRequest, BeginFrameRequest, CreateSessionRequest,
        CreateSwapchainRequest, EndFrameRequest, FrameSyncDesc, ProjectionLayerDesc,
        ProjectionViewDesc, ReleaseSwapchainImageRequest, RenderHandshakeRequest, RenderOkEnvelope,
        RenderRequestEnvelope, SwapchainSubImageRect, WaitFrameRequest, WaitSwapchainImageRequest,
    };
    use pico_ipc::version::IpcVersion;

    use crate::openxr_ipc::{FrameConsumeMode, SubmittedOpenXrFrame, SwapchainAllocMode};
    use crate::udp_probe::UdpProbeStatsUpdate;
    use crate::wireless_stream::{
        CompletedOpenXrConsume, VrStereoWirelessWorker, WirelessStreamTelemetryUpdate,
    };

    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-vr-no-fallback-test-{}", std::process::id()))
            .expect("create test tracking shm"),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));
    let captured_tx = Arc::new(std::sync::Mutex::new(None));
    core.audio_bridge = crate::audio::AudioBridge::new(
        Box::new(SharedTestAudioBackend {
            captured_tx: Arc::clone(&captured_tx),
        }),
        Arc::clone(&core.media_gate),
    );
    core.swapchain_alloc_mode = SwapchainAllocMode::MetadataOnly { slot_count: 1 };
    core.frame_consume_mode = FrameConsumeMode::DeferredAutoDrain;

    // 同时挂载默认排空器 `openxr_frame_tx` 与满队列 `vr_worker`，验证满队列时绝不泄漏到 `openxr_frame_tx`！
    let (default_drain_tx, mut default_drain_rx) = mpsc::channel::<SubmittedOpenXrFrame>(8);
    core.set_openxr_frame_tx(Some(default_drain_tx));
    let (udp_tx, _udp_rx) = mpsc::channel::<UdpProbeStatsUpdate>(4);
    let (tel_tx, _tel_rx) = mpsc::channel::<WirelessStreamTelemetryUpdate>(4);
    let (vr_complete_tx, mut vr_complete_rx) = mpsc::channel::<CompletedOpenXrConsume>(8);
    core.set_wireless_runtime_channels(udp_tx, tel_tx, vr_complete_tx);

    let conn_id = core.allocate_conn_id();
    let grant = core.media_gate.grant();
    let mut session = AuthorizedSession::new(
        "VR-HMD".to_owned(),
        "192.168.51.88".to_owned(),
        grant,
        Arc::clone(&shm_writer),
    );
    session.wireless.active_mode = ActiveStreamingMode::VrStereo;
    session.wireless.vr_worker = Some(VrStereoWirelessWorker::mock_saturated_for_test());
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    let _ = core
        .process_render_request(
            1,
            RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
                client_version: IpcVersion::CURRENT,
                application_name: "vr-full-queue-test".to_owned(),
                attach_client_token: None,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let session_id = match core
        .process_render_request(
            1,
            RenderRequestEnvelope::CreateSession(CreateSessionRequest {
                vulkan_device_uuid: [0u8; 16],
            }),
            Vec::new(),
        )
        .0
        .unwrap()
    {
        RenderOkEnvelope::CreateSession(ok) => ok.session_id,
        other => panic!("unexpected {other:?}"),
    };
    let swapchain_id = match core
        .process_render_request(
            1,
            RenderRequestEnvelope::CreateSwapchain(CreateSwapchainRequest {
                session_id,
                width: 64,
                height: 64,
                format: 37,
                array_size: 2,
                sample_count: 1,
                usage_flags: 1,
            }),
            Vec::new(),
        )
        .0
        .unwrap()
    {
        RenderOkEnvelope::CreateSwapchain(ok) => ok.swapchain_id,
        other => panic!("unexpected {other:?}"),
    };

    let _ = core
        .process_render_request(
            1,
            RenderRequestEnvelope::WaitFrame(WaitFrameRequest { session_id }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            1,
            RenderRequestEnvelope::BeginFrame(BeginFrameRequest { session_id }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            1,
            RenderRequestEnvelope::AcquireSwapchainImage(AcquireSwapchainImageRequest {
                session_id,
                swapchain_id,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            1,
            RenderRequestEnvelope::WaitSwapchainImage(WaitSwapchainImageRequest {
                session_id,
                swapchain_id,
                timeout_ns: 0,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            1,
            RenderRequestEnvelope::ReleaseSwapchainImage(ReleaseSwapchainImageRequest {
                session_id,
                swapchain_id,
            }),
            Vec::new(),
        )
        .0
        .unwrap();

    // 构造未触发的管道读端作为 `sync_fd`，验证满队列丢帧前必须先等 `sync_fd` 可读就绪才归还槽位。
    let mut pipe_fds = [0i32; 2];
    assert_eq!(
        unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) },
        0
    );
    let sync_read_fd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
    let sync_write_fd = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };

    let layer = ProjectionLayerDesc {
        views: vec![ProjectionViewDesc {
            sub_image: SwapchainSubImageRect {
                swapchain_id,
                array_index: 0,
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
            position_xyz: [0.0, 0.0, 0.0],
            fov_radians: [-0.5, 0.5, 0.5, -0.5],
        }],
        render_head_pose: None,
    };
    let (ef_resp, _) = core.process_render_request(
        1,
        RenderRequestEnvelope::EndFrame(EndFrameRequest {
            session_id,
            display_time: pico_ipc::time::MonotonicNs::from_raw_ns(20_000_000),
            layers: vec![layer],
            sync: FrameSyncDesc {
                timeline_semaphore_value: None,
                has_acquire_fence_fd: true,
            },
        }),
        vec![sync_read_fd],
    );
    assert!(matches!(ef_resp, Ok(RenderOkEnvelope::EndFrame(_))));
    assert_eq!(core.vr_worker_rejected_frames(), 1);
    assert!(
        default_drain_rx.try_recv().is_err(),
        "vr_worker full queue MUST NEVER bypass or leak frames to default openxr_frame_tx"
    );

    // `sync_fd` 尚未可读前，槽位不得提前归还！
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        vr_complete_rx.try_recv().is_err(),
        "rejected VR frame must wait for GPU sync_fd before reclaiming swapchain slot"
    );

    // 模拟 GPU 完成写入触发 `sync_fd` 可读 -> 后台回收线程立即通过 `vr_complete_tx` 归还槽位。
    drop(sync_write_fd);
    let reclaimed = tokio::time::timeout(Duration::from_secs(2), vr_complete_rx.recv())
        .await
        .expect("must receive slot reclaim after sync_fd signals")
        .expect("vr_complete_rx closed");
    assert_eq!(reclaimed.session_id, session_id);
    assert_eq!(reclaimed.in_flight_slots, vec![(swapchain_id, 0)]);
    assert!(default_drain_rx.try_recv().is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn vr_hevc10_effective_coded_tracks_and_xrizer_session_recreate_grace_and_stale_transition_guard()
 {
    let _gpu_guard = DAEMON_CORE_GPU_LOCK.lock().await;
    use pico_ipc::control::{VideoCodecCapability, VrCodecPreference, VrResolutionPreset};
    use pico_ipc::render::{
        CreateSessionOk, CreateSessionRequest, DestroySessionRequest, RenderHandshakeOk,
        RenderHandshakeRequest, RenderOkEnvelope, RenderRequestEnvelope,
    };
    use pico_ipc::version::IpcVersion;
    use pico_protocol::messages::{
        ApplyConnectPermissionRequest, ConnectToExternalDeviceRequest, DeviceInfo,
        PicoConnectState, StartSteamVrStreamingRequest, VideoBitDepthKind,
    };

    let PchTestHarness {
        mut core,
        mut out_rx,
        ..
    } = setup_authorized_core_for_pch_test("vr-official-contract", false, None, None);
    core.host_capabilities
        .video_and_memory
        .supported_codecs
        .push(VideoCodecCapability::Hevc10Bit);
    core.config_store.streaming.game_resolution = VrResolutionPreset::Hd; // 2208 -> effective 1104 -> coded 1152
    core.config_store.streaming.game_codec = VrCodecPreference::Hevc10Bit;
    core.sync_vr_encode_config_from_streaming();
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    // 1) 已授权态收到 ApplyConnectPermissionRequest 返回 state_type == Connected(3)；
    //    同连接重复 ConnectRequest 幂等返回 ConnectResponse(Connected) 绝不静默丢包。
    let conn_id = core.connection.conn_id().expect("authorized conn_id");
    core.handle_pre_auth_ch1(
        conn_id,
        PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd_p4u".to_owned(),
                device_name: "a9210".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "5.12.0".to_owned(),
            }),
            connection_type: ConnectionType::Tcp.as_i32(),
            token: String::new(),
        }),
    );
    let perm_envs = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(perm_envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(r))
            if r.state_type == PicoConnectState::Connected.as_i32()
    )));

    core.handle_pre_auth_ch1(
        conn_id,
        PreAuthCh1Event::ConnectRequest(Box::new(ConnectToExternalDeviceRequest {
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            local_address: "192.168.51.16".to_owned(),
            peer_address: "192.168.51.10".to_owned(),
            is_only_km_reverse_control: false,
            hmd_device_info: None,
            app_info: None,
        })),
    );
    let dup_conn_envs = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(dup_conn_envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(r))
            if r.result.as_ref().is_some_and(|res| res.result_code == 0)
                && r.state_type == PicoConnectState::Connected.as_i32()
    )));

    // 2) OpenXR Handshake 下发当前档位推荐分辨率 2208x2208，CreateSession 进入 Ready(2)
    let (hs_resp, hs_fds) = core.process_render_request(
        77,
        RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: "xrizer-test".to_owned(),
            attach_client_token: None,
        }),
        Vec::new(),
    );
    assert_eq!(hs_fds.len(), 1);
    match hs_resp.expect("handshake ok") {
        RenderOkEnvelope::Handshake(RenderHandshakeOk {
            recommended_eye_width,
            recommended_eye_height,
            ..
        }) => {
            assert_eq!(
                (recommended_eye_width, recommended_eye_height),
                (2208, 2208)
            );
        }
        other => panic!("unexpected handshake response: {other:?}"),
    }

    let (cs1_resp, _) = core.process_render_request(
        77,
        RenderRequestEnvelope::CreateSession(CreateSessionRequest {
            vulkan_device_uuid: [0x11; 16],
        }),
        Vec::new(),
    );
    let sid1 = match cs1_resp.expect("create session 1") {
        RenderOkEnvelope::CreateSession(CreateSessionOk { session_id }) => session_id,
        other => panic!("unexpected: {other:?}"),
    };
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    assert_eq!(
        core.authorized_session().unwrap().wireless.steamvr_state,
        SteamVrState::Ready
    );

    // 2.5) 模拟桌面冷启动 xrizer 在 Ready(2) 握手窗口（头显尚未发回 StartSteamVrStreamingRequest）内
    //      DestroySession(sid1) -> CreateSession(sid1_b)：必须启用宽限期保持 Ready(2)，绝不抖动发 Standby(1)！
    let _ = core.process_render_request(
        77,
        RenderRequestEnvelope::DestroySession(DestroySessionRequest { session_id: sid1 }),
        Vec::new(),
    );
    assert!(
        core.next_openxr_session_exit_deadline().is_some(),
        "Ready(2) state with live OpenXR socket must hold recreate grace"
    );
    assert!(
        drain_outbound_ch1_envelopes(&mut out_rx).is_empty(),
        "must NOT emit premature UpdateSteamVrState(Standby=1) during Ready recreate window"
    );
    assert_eq!(
        core.authorized_session().unwrap().wireless.steamvr_state,
        SteamVrState::Ready
    );
    let (cs1b_resp, _) = core.process_render_request(
        77,
        RenderRequestEnvelope::CreateSession(CreateSessionRequest {
            vulkan_device_uuid: [0x11; 16],
        }),
        Vec::new(),
    );
    let sid1 = match cs1b_resp.expect("create session 1b") {
        RenderOkEnvelope::CreateSession(CreateSessionOk { session_id }) => session_id,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(core.next_openxr_session_exit_deadline().is_none());
    assert!(drain_outbound_ch1_envelopes(&mut out_rx).is_empty());

    // 3) 启动 HEVC 10-bit VR 流：核验 VideoCodecParam.bit_depth == 1、coded == 1152、display(effective) == 1104
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        StartSteamVrStreamingRequest {
            request_id: "start_vr_hevc10".to_owned(),
        },
    ));
    let start_envs = drain_outbound_ch1_envelopes(&mut out_rx);
    let vr_param_req = start_envs
        .iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::SteamVr.as_i32() =>
            {
                Some((**r).clone())
            }
            _ => None,
        })
        .expect("must emit SetStreamingSessionParamRequest(SteamVr)");
    let tracks = &vr_param_req
        .session_param
        .as_ref()
        .expect("session_param")
        .video_tracks;
    assert_eq!(tracks.len(), 2);
    for vt in tracks {
        assert_eq!((vt.src_width, vt.src_height), (2208, 2208));
        assert_eq!((vt.display_width, vt.display_height), (1104, 1104));
        let cp = vt.codec_param.as_ref().expect("codec_param");
        assert_eq!((cp.coded_width, cp.coded_height), (1152, 1152));
        assert_eq!(cp.bit_depth, VideoBitDepthKind::Bit10.as_i32());
    }

    // 4) 模拟 xrizer 在存活连接上 DestroySession(sid1) -> 35ms 后 CreateSession(sid2)：
    //    宽限期内绝不发拆轨 Transition，VR 流无缝保持 ActiveStreamingMode::VrStereo！
    let (ds1_resp, _) = core.process_render_request(
        77,
        RenderRequestEnvelope::DestroySession(DestroySessionRequest { session_id: sid1 }),
        Vec::new(),
    );
    assert!(matches!(ds1_resp, Ok(RenderOkEnvelope::DestroySession(_))));
    assert!(core.next_openxr_session_exit_deadline().is_some());
    assert!(
        drain_outbound_ch1_envelopes(&mut out_rx).is_empty(),
        "DestroySession on live client socket must hold VR stream during recreate grace"
    );
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::VrStereo
    );

    let (cs2_resp, _) = core.process_render_request(
        77,
        RenderRequestEnvelope::CreateSession(CreateSessionRequest {
            vulkan_device_uuid: [0x11; 16],
        }),
        Vec::new(),
    );
    let sid2 = match cs2_resp.expect("create session 2") {
        RenderOkEnvelope::CreateSession(CreateSessionOk { session_id }) => session_id,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(core.next_openxr_session_exit_deadline().is_none());
    assert!(drain_outbound_ch1_envelopes(&mut out_rx).is_empty());
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::VrStereo
    );

    // 5) 模拟连续两次 Transition (T1 -> T2) 后立即重进 VR 时：
    //    无论是更早的 T1 还是 T2 的迟到响应，或前一次同模式 SteamVr 请求的迟到响应，均被 latest_session_param_req_id 精准拦截！
    let _ = core.exit_vr_streaming_to_desktop();
    let stale_tr1_id =
        wait_outbound_ch1_envelopes_matching(&mut out_rx, Duration::from_secs(2), |envs| {
            envs.iter().any(|e| {
                matches!(
                    e,
                    Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                        if r.action_type == SessionActionType::Transition.as_i32()
                )
            })
        })
        .await
        .into_iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::Transition.as_i32() =>
            {
                Some(r.request_id)
            }
            _ => None,
        })
        .expect("must emit Transition T1");

    // 模拟紧接着又发了一次 StopDisplayStreaming 触发第二条 Transition T2
    core.handle_auth_ch1(AuthCh1Event::StopDisplayStreamingRequest(
        pico_protocol::messages::StopDisplayStreamingRequest {
            request_id: "stop_disp_t2".to_owned(),
            reason_or_flag: 0,
            display_id: String::new(),
        },
    ));
    let stale_tr2_id = drain_outbound_ch1_envelopes(&mut out_rx)
        .into_iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::Transition.as_i32() =>
            {
                Some(r.request_id)
            }
            _ => None,
        })
        .expect("must emit Transition T2");
    assert_ne!(stale_tr1_id, stale_tr2_id);

    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        StartSteamVrStreamingRequest {
            request_id: "restart_vr_2".to_owned(),
        },
    ));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::VrStereo
    );

    // 注入 T1、T2 以及旧 vr_param_req（同模式 SteamVr 旧请求）的迟到响应 -> 全部必须被丢弃！
    for stale_id in [stale_tr1_id, stale_tr2_id] {
        core.handle_auth_ch1(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: stale_id,
                action_type: SessionActionType::Transition.as_i32(),
                session_param: None,
            },
        )));
        assert_eq!(
            core.authorized_session().unwrap().wireless.active_mode,
            ActiveStreamingMode::VrStereo,
            "stale Transition response (including T1 before T2) must NOT kill newly restarted VR stream"
        );
    }
    let mut bogus_old_vr_sp = vr_param_req.session_param.clone().unwrap();
    bogus_old_vr_sp.control_track.as_mut().unwrap().transport =
        Some(pico_protocol::messages::TransportParam {
            connection_type: ConnectionType::Tcp.as_i32(),
            direction: pico_protocol::messages::TrackDirection::Duplex.as_i32(),
            channel_id: 99,
        });
    core.handle_auth_ch1(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
        SetStreamingSessionParamResponse {
            request_id: vr_param_req.request_id.clone(),
            action_type: SessionActionType::SteamVr.as_i32(),
            session_param: Some(bogus_old_vr_sp),
        },
    )));
    assert_ne!(
        core.authorized_session()
            .unwrap()
            .wireless
            .hmd_control_channel,
        Some(99),
        "same-mode stale SteamVr response must NOT overwrite control channel of newer VR session"
    );

    // 6) DestroySession(sid2) 后客户端连接彻底断开 -> 0ms 立即拆轨退出 VR
    let _ = core.process_render_request(
        77,
        RenderRequestEnvelope::DestroySession(DestroySessionRequest { session_id: sid2 }),
        Vec::new(),
    );
    assert!(core.next_openxr_session_exit_deadline().is_some());
    core.handle_render_event(crate::openxr_ipc::RenderServerEvent::ClientDisconnected {
        client_id: 77,
    });
    assert!(core.next_openxr_session_exit_deadline().is_none());
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::Idle
    );
}

#[tokio::test(flavor = "current_thread")]
async fn proton_probe_grace_window_start_vr_and_disconnect_or_expiry_never_deadlocks_vr() {
    let _gpu_guard = DAEMON_CORE_GPU_LOCK.lock().await;
    use pico_ipc::control::VideoCodecCapability;
    use pico_ipc::render::{
        CreateSessionOk, CreateSessionRequest, DestroySessionRequest, RenderHandshakeRequest,
        RenderOkEnvelope, RenderRequestEnvelope,
    };
    use pico_ipc::version::IpcVersion;
    use pico_protocol::messages::{
        RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM, StartSteamVrStreamingRequest, SteamVrState,
        StopSteamVrStreamingRequest,
    };

    let PchTestHarness {
        mut core,
        mut out_rx,
        ..
    } = setup_authorized_core_for_pch_test("proton-probe-vr-exit", false, None, None);
    core.host_capabilities
        .video_and_memory
        .supported_codecs
        .push(VideoCodecCapability::Hevc10Bit);
    core.sync_vr_encode_config_from_streaming();
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    // -------------------------------------------------------------------------
    // 场景 1（实机 22:39:10 复现）：Proton 预检 CreateSession -> 9ms 后 DestroySession（socket 仍活，挂 800ms 宽限期）
    // -> 宽限期内头显发来 StartSteamVrStreamingRequest -> 不得清空宽限期；
    // -> 随后预检进程关闭 openxr.sock (ClientDisconnected) 且无新游戏会话接入 -> 必须立刻拆轨退出 VR 回桌面！
    // -------------------------------------------------------------------------
    let _ = core
        .process_render_request(
            101,
            RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
                client_version: IpcVersion::CURRENT,
                application_name: "proton-vr-probe".to_owned(),
                attach_client_token: None,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let sid1 = match core
        .process_render_request(
            101,
            RenderRequestEnvelope::CreateSession(CreateSessionRequest {
                vulkan_device_uuid: [0x21; 16],
            }),
            Vec::new(),
        )
        .0
        .unwrap()
    {
        RenderOkEnvelope::CreateSession(CreateSessionOk { session_id }) => session_id,
        other => panic!("unexpected: {other:?}"),
    };
    let ready_envs = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(ready_envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
            if ev.steamvr_state == SteamVrState::Ready.as_i32()
    )));

    let _ = core
        .process_render_request(
            101,
            RenderRequestEnvelope::DestroySession(DestroySessionRequest { session_id: sid1 }),
            Vec::new(),
        )
        .0
        .unwrap();
    assert_eq!(core.openxr_registry.active_session_count(), 0);
    let grace_before_start = core
        .next_openxr_session_exit_deadline()
        .expect("DestroySession on live socket must arm 800ms recreate grace");

    // 宽限期内头显响应 Ready(2) 发来 StartSteamVrStreamingRequest
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        StartSteamVrStreamingRequest {
            request_id: "probe_start_in_grace".to_owned(),
        },
    ));
    assert_eq!(
        core.next_openxr_session_exit_deadline(),
        Some(grace_before_start),
        "StartSteamVrStreamingRequest with 0 active sessions MUST preserve 800ms grace deadline"
    );
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::VrStereo
    );
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    // 预检进程退出关闭 openxr.sock：尽管 prev_count==0 且 removed==0，必须立刻触发退出 VR 回桌面！
    core.handle_render_event(crate::openxr_ipc::RenderServerEvent::ClientDisconnected {
        client_id: 101,
    });
    assert!(core.next_openxr_session_exit_deadline().is_none());
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::Idle
    );
    assert_eq!(
        core.authorized_session().unwrap().wireless.steamvr_state,
        SteamVrState::Standby
    );
    let exit_envs =
        wait_outbound_ch1_envelopes_matching(&mut out_rx, Duration::from_secs(2), |envs| {
            envs.iter().any(|e| {
                matches!(
                    e,
                    Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                        if r.action_type == SessionActionType::Transition.as_i32()
                )
            }) && envs.iter().any(|e| {
                matches!(
                    e,
                    Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                        if ev.steamvr_state == SteamVrState::Standby.as_i32()
                )
            })
        })
        .await;
    assert!(exit_envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
            if r.action_type == SessionActionType::Transition.as_i32()
                && r.session_param.as_ref().is_some_and(|sp| sp.video_tracks.is_empty())
    )));
    assert!(exit_envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
            if ev.steamvr_state == SteamVrState::Standby.as_i32()
    )));

    // -------------------------------------------------------------------------
    // 场景 2（反向竞态）：ClientDisconnected 已先退回 Standby(1) 后，头显在途迟到的 StartSteamVrStreamingRequest 到达
    // -> 必须明确拒绝并回推 Standby(1)，绝不得拉起 0 会话 VrStereo！
    // -------------------------------------------------------------------------
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        StartSteamVrStreamingRequest {
            request_id: "stale_in_flight_start".to_owned(),
        },
    ));
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::Idle
    );
    assert_eq!(
        core.authorized_session().unwrap().wireless.steamvr_state,
        SteamVrState::Standby
    );
    let reject_envs = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(reject_envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::StartSteamVrStreamingResponse(r))
            if r.request_id == "stale_in_flight_start"
                && r.result.as_ref().is_some_and(|res| res.result_code == RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM)
    )));
    assert!(reject_envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
            if ev.steamvr_state == SteamVrState::Standby.as_i32()
    )));
    assert!(!reject_envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
            if r.action_type == SessionActionType::SteamVr.as_i32()
    )));

    // -------------------------------------------------------------------------
    // 场景 3（宽限期超时兜底）：预检进程销毁会话后卡住不断开 openxr.sock，宽限期内拉起 VrStereo 后
    // 800ms 到期无新会话创建 -> expire_pending_openxr_session_exit 必须自动拆轨退回桌面！
    // -------------------------------------------------------------------------
    let _ = core
        .process_render_request(
            102,
            RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
                client_version: IpcVersion::CURRENT,
                application_name: "hanging-probe".to_owned(),
                attach_client_token: None,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let sid2 = match core
        .process_render_request(
            102,
            RenderRequestEnvelope::CreateSession(CreateSessionRequest {
                vulkan_device_uuid: [0x22; 16],
            }),
            Vec::new(),
        )
        .0
        .unwrap()
    {
        RenderOkEnvelope::CreateSession(CreateSessionOk { session_id }) => session_id,
        other => panic!("unexpected: {other:?}"),
    };
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    let _ = core
        .process_render_request(
            102,
            RenderRequestEnvelope::DestroySession(DestroySessionRequest { session_id: sid2 }),
            Vec::new(),
        )
        .0
        .unwrap();
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        StartSteamVrStreamingRequest {
            request_id: "hang_start_in_grace".to_owned(),
        },
    ));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    let deadline = core
        .next_openxr_session_exit_deadline()
        .expect("grace deadline must remain armed when active_session_count == 0");
    core.expire_pending_openxr_session_exit(deadline);
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::Idle
    );
    assert_eq!(
        core.authorized_session().unwrap().wireless.steamvr_state,
        SteamVrState::Standby
    );
    let expire_envs =
        wait_outbound_ch1_envelopes_matching(&mut out_rx, Duration::from_secs(2), |envs| {
            envs.iter().any(|e| {
                matches!(
                    e,
                    Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                        if r.action_type == SessionActionType::Transition.as_i32()
                )
            }) && envs.iter().any(|e| {
                matches!(
                    e,
                    Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                        if ev.steamvr_state == SteamVrState::Standby.as_i32()
                )
            })
        })
        .await;
    assert!(expire_envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
            if r.action_type == SessionActionType::Transition.as_i32()
    )));
    assert!(expire_envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
            if ev.steamvr_state == SteamVrState::Standby.as_i32()
    )));
    core.handle_render_event(crate::openxr_ipc::RenderServerEvent::ClientDisconnected {
        client_id: 102,
    });
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    // -------------------------------------------------------------------------
    // 场景 4（正常 xrizer 快速重建不受误伤）：宽限期内收到 StartSteamVrStreamingRequest 后，
    // 35ms 内同一客户端重建 CreateSession(sid4) -> 清空宽限期并无缝保持 VrStereo；
    // 随后头显主动发 StopSteamVRStreamingRequest -> 按官方顺序下发 Transition -> Response -> Standby(1)。
    // -------------------------------------------------------------------------
    let _ = core
        .process_render_request(
            103,
            RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
                client_version: IpcVersion::CURRENT,
                application_name: "xrizer-real-game".to_owned(),
                attach_client_token: None,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let sid3 = match core
        .process_render_request(
            103,
            RenderRequestEnvelope::CreateSession(CreateSessionRequest {
                vulkan_device_uuid: [0x23; 16],
            }),
            Vec::new(),
        )
        .0
        .unwrap()
    {
        RenderOkEnvelope::CreateSession(CreateSessionOk { session_id }) => session_id,
        other => panic!("unexpected: {other:?}"),
    };
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    let _ = core
        .process_render_request(
            103,
            RenderRequestEnvelope::DestroySession(DestroySessionRequest { session_id: sid3 }),
            Vec::new(),
        )
        .0
        .unwrap();
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        StartSteamVrStreamingRequest {
            request_id: "xrizer_start_in_grace".to_owned(),
        },
    ));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(core.next_openxr_session_exit_deadline().is_some());

    let _sid4 = match core
        .process_render_request(
            103,
            RenderRequestEnvelope::CreateSession(CreateSessionRequest {
                vulkan_device_uuid: [0x23; 16],
            }),
            Vec::new(),
        )
        .0
        .unwrap()
    {
        RenderOkEnvelope::CreateSession(CreateSessionOk { session_id }) => session_id,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(core.next_openxr_session_exit_deadline().is_none());
    assert!(drain_outbound_ch1_envelopes(&mut out_rx).is_empty());
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::VrStereo
    );

    // 头显端主动退出 VR（42 字节 StopSteamVRStreamingRequest）
    core.handle_auth_ch1(AuthCh1Event::StopSteamVrStreamingRequest(
        StopSteamVrStreamingRequest {
            request_id: "stop_vr_1".to_owned(),
        },
    ));
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::Idle
    );
    assert_eq!(
        core.authorized_session().unwrap().wireless.steamvr_state,
        SteamVrState::Standby
    );
    let stop_vr_envs = drain_outbound_ch1_envelopes(&mut out_rx);
    let stop_names: Vec<&'static str> = stop_vr_envs
        .iter()
        .map(Ch1EventEnvelope::event_name)
        .collect();
    assert_eq!(
        &stop_names[..3],
        &[
            "SetStreamingSessionParamRequest",
            "StopSteamVRStreamingResponse",
            "UpdateSteamVRStateEvent",
        ]
    );
    assert!(matches!(
        &stop_vr_envs[0],
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
            if r.action_type == SessionActionType::Transition.as_i32()
                && r.session_param.as_ref().is_some_and(|sp| sp.video_tracks.is_empty())
    ));
    assert!(matches!(
        &stop_vr_envs[1],
        Ch1EventEnvelope::Auth(AuthCh1Event::StopSteamVrStreamingResponse(r))
            if r.request_id == "stop_vr_1" && r.result.as_ref().is_some_and(|res| res.result_code == 0)
    ));
    assert!(matches!(
        &stop_vr_envs[2],
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
            if ev.steamvr_state == SteamVrState::Standby.as_i32()
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn user_disconnect_during_vr_stereo_and_ready_emits_ordered_teardown_disconnect_and_idle_state()
 {
    let _gpu_guard = DAEMON_CORE_GPU_LOCK.lock().await;
    use pico_protocol::messages::{
        LaunchSteamVrRequest, PicoConnectState, StartSteamVrStreamingRequest, SteamVrState,
    };

    // 1) VrStereo 态主动断开 -> 必须按序下发 Transition -> UpdateSteamVRState(1) -> StreamingDebugOptions
    //    -> DisconnectFromPeerDeviceRequest(code=1, "PC app stop connecting") -> UpdateDeviceStateEvent(Idle=1)
    let PchTestHarness {
        mut core,
        mut out_rx,
        ..
    } = setup_authorized_core_for_pch_test("vr-disconnect-order", false, None, None);
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    core.handle_auth_ch1(AuthCh1Event::LaunchSteamVrRequest(LaunchSteamVrRequest {
        request_id: "disc_launch".to_owned(),
    }));
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        StartSteamVrStreamingRequest {
            request_id: "disc_start".to_owned(),
        },
    ));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    assert_eq!(
        core.authorized_session().unwrap().wireless.active_mode,
        ActiveStreamingMode::VrStereo
    );

    core.trigger_user_disconnect().unwrap();
    assert!(matches!(core.connection, ConnectionSlot::Ch1Idle { .. }));
    assert_eq!(core.media_gate.current_authorized_gen(), 0);
    let vr_disc_envs = drain_outbound_ch1_envelopes(&mut out_rx);
    let vr_disc_names: Vec<&'static str> = vr_disc_envs
        .iter()
        .map(Ch1EventEnvelope::event_name)
        .collect();
    assert_eq!(
        vr_disc_names,
        vec![
            "SetStreamingSessionParamRequest",
            "UpdateSteamVRStateEvent",
            "StreamingDebugOptionsEvent",
            "DisconnectFromPeerDeviceRequest",
            "UpdateDeviceStateEvent",
        ]
    );
    assert!(matches!(
        &vr_disc_envs[0],
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
            if r.action_type == SessionActionType::Transition.as_i32()
                && r.session_param.as_ref().is_some_and(|sp| sp.video_tracks.is_empty())
    ));
    assert!(matches!(
        &vr_disc_envs[1],
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
            if ev.steamvr_state == SteamVrState::Standby.as_i32()
    ));
    assert!(matches!(
        &vr_disc_envs[3],
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(req))
            if req.connection_type == ConnectionType::Tcp.as_i32()
                && req.reason.as_ref().is_some_and(|r| r.result_code == 1 && r.description == "PC app stop connecting")
    ));
    assert!(matches!(
        &vr_disc_envs[4],
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(ev))
            if ev.state_type == PicoConnectState::Idle.as_i32()
    ));

    // 2) Ready(2) 握手过渡态主动断开 -> 必须按序下发 UpdateSteamVRState(1) -> DisconnectFromPeerDeviceRequest -> UpdateDeviceStateEvent(Idle=1)
    let PchTestHarness {
        core: mut core2,
        out_rx: mut out_rx2,
        ..
    } = setup_authorized_core_for_pch_test("ready-disconnect-order", false, None, None);
    let _ = drain_outbound_ch1_envelopes(&mut out_rx2);
    core2.handle_auth_ch1(AuthCh1Event::LaunchSteamVrRequest(LaunchSteamVrRequest {
        request_id: "ready_launch".to_owned(),
    }));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx2);
    assert_eq!(
        core2.authorized_session().unwrap().wireless.steamvr_state,
        SteamVrState::Ready
    );

    core2.trigger_user_disconnect().unwrap();
    assert!(matches!(core2.connection, ConnectionSlot::Ch1Idle { .. }));
    let ready_disc_envs = drain_outbound_ch1_envelopes(&mut out_rx2);
    let ready_disc_names: Vec<&'static str> = ready_disc_envs
        .iter()
        .map(Ch1EventEnvelope::event_name)
        .collect();
    assert_eq!(
        ready_disc_names,
        vec![
            "UpdateSteamVRStateEvent",
            "DisconnectFromPeerDeviceRequest",
            "UpdateDeviceStateEvent",
        ]
    );
    assert!(matches!(
        &ready_disc_envs[0],
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
            if ev.steamvr_state == SteamVrState::Standby.as_i32()
    ));
    assert!(matches!(
        &ready_disc_envs[2],
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(ev))
            if ev.state_type == PicoConnectState::Idle.as_i32()
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn repeated_exit_vr_streaming_cancels_prior_draining_worker_and_blocks_stale_t1_after_t2() {
    let _gpu_guard = DAEMON_CORE_GPU_LOCK.lock().await;
    use pico_protocol::messages::{
        LaunchSteamVrRequest, StartSteamVrStreamingRequest, SteamVrState,
    };

    let PchTestHarness {
        mut core,
        mut out_rx,
        ..
    } = setup_authorized_core_for_pch_test("repeat-exit-vr-cancel", false, None, None);
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    // 1) 完成 Launch -> Start -> SetStreamingSessionParamResponse(SteamVr)，拉起真实 vr_worker
    core.handle_auth_ch1(AuthCh1Event::LaunchSteamVrRequest(LaunchSteamVrRequest {
        request_id: "rep_exit_launch".to_owned(),
    }));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        StartSteamVrStreamingRequest {
            request_id: "rep_exit_start".to_owned(),
        },
    ));
    let vr_req = drain_outbound_ch1_envelopes(&mut out_rx)
        .into_iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::SteamVr.as_i32() =>
            {
                Some(*r)
            }
            _ => None,
        })
        .expect("must emit SteamVr SetStreamingSessionParamRequest");
    let vr_sp = vr_req.session_param.clone().unwrap();
    let old_fb_channels: Vec<u8> = vr_sp
        .video_tracks
        .iter()
        .filter_map(|t| t.transport.as_ref().map(|tp| tp.channel_id as u8))
        .collect();
    assert_eq!(old_fb_channels.len(), 2);

    core.handle_auth_ch1(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
        SetStreamingSessionParamResponse {
            request_id: vr_req.request_id,
            action_type: SessionActionType::SteamVr.as_i32(),
            session_param: Some(vr_sp),
        },
    )));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        core.authorized_session()
            .unwrap()
            .wireless
            .vr_worker
            .is_some(),
        "SetStreamingSessionParamResponse(SteamVr) must spawn real vr_worker"
    );

    // 2) 连续两次调用 exit_vr_streaming_to_desktop()：
    //    第 1 次把 vr_worker 转入后台排空携带 T1；第 2 次在排空期间立刻再调，必须取消旧排空线程、递增媒体世代并直发 T2
    core.exit_vr_streaming_to_desktop().unwrap();
    let t1_id = core
        .authorized_session()
        .unwrap()
        .wireless
        .latest_session_param_req_id
        .clone()
        .expect("first exit must record T1");
    assert!(
        core.authorized_session()
            .unwrap()
            .wireless
            .has_draining_vr_workers(),
        "first exit must register draining VR worker cancel flag"
    );

    core.exit_vr_streaming_to_desktop().unwrap();
    let t2_id = core
        .authorized_session()
        .unwrap()
        .wireless
        .latest_session_param_req_id
        .clone()
        .expect("second exit must record T2");
    assert_ne!(t1_id, t2_id);
    assert!(
        !core
            .authorized_session()
            .unwrap()
            .wireless
            .has_draining_vr_workers(),
        "second exit_vr_streaming_to_desktop must cancel prior draining VR workers"
    );

    // 等待后台旧排空线程收尾，断言出站队列只收到 T2 且绝不出现 T1 倒灌
    tokio::time::sleep(Duration::from_millis(60)).await;
    let envs = drain_outbound_ch1_envelopes(&mut out_rx);
    let transition_ids: Vec<String> = envs
        .iter()
        .filter_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::Transition.as_i32() =>
            {
                Some(r.request_id.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        transition_ids,
        vec![t2_id.clone()],
        "stale T1 from canceled draining worker must never leak after T2"
    );
    assert!(envs.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
            if ev.steamvr_state == SteamVrState::Standby.as_i32()
    )));

    // 头显回复 T2 后必须正常提交入站通道表、卸载旧 VR 视频反馈通道
    core.handle_auth_ch1(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
        SetStreamingSessionParamResponse {
            request_id: t2_id,
            action_type: SessionActionType::Transition.as_i32(),
            session_param: None,
        },
    )));
    for &fb_ch in &old_fb_channels {
        assert!(matches!(
            core.channel_table.classify(fb_ch),
            crate::channel_table::ChannelRoute::DropUnregistered
        ));
    }
}
