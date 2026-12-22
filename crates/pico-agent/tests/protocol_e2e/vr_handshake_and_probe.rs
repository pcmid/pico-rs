use std::time::Duration;

use crate::harness::*;
use pico_agent::runtime::start_agent_runtime;
use pico_ipc::control::{
    HostCapabilities, VerificationMode, VideoAndMemoryCapabilities, VideoCodecCapability,
    VideoEncoderBackendKind,
};
use pico_ipc::version::IpcVersion;
use pico_protocol::ch0::{
    CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PDC, SWITCH_NAME_PICO_CONNECT,
    build_allocate_switch_channel_request, build_allocate_switch_channel_response,
    build_clock_sync_request, build_connect_peer_service_request,
};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event};
use pico_protocol::config::HostConnectPolicy;
use pico_protocol::frame::{CHANNEL_CH0, Prc1Preamble};
use pico_protocol::messages::{
    ApplyConnectPermissionRequest, ClockSyncRequest, ConnectPeerServiceRequest,
    ConnectToExternalDeviceRequest, ConnectionType, DeviceInfo, KeepAliveMessage, PicoConnectState,
    ServiceInfo, ServiceType,
};
use prost::Message;
use tokio::net::TcpStream;

static PROTOCOL_E2E_GPU_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vr_entry_handshake_game_env_steamvr_state_and_auto_openxr_session_transitions() {
    let _gpu_guard = PROTOCOL_E2E_GPU_LOCK.lock().await;
    use pico_ipc::control::ActiveStreamingMode;
    use pico_ipc::render::{
        CreateSessionRequest, DestroySessionRequest, RenderHandshakeRequest, RenderIpcClient,
    };
    use pico_protocol::messages::{
        ConnectPeerServiceResponse, GetSteamVrStateRequest, OperateGameEnvCheckEvent,
        SessionActionType, StartSteamVrStreamingRequest,
    };

    // -------------------------------------------------------------------------
    // Part A: 无 Vulkan Video 硬件编码能力时，UpdateGameEnvState=-1 且 SteamVR 状态=0
    // -------------------------------------------------------------------------
    let tmp_a = tempfile::tempdir().unwrap();
    let mut cfg_a = test_runtime_config(&tmp_a);
    cfg_a.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: false,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg_a.host_capabilities_override = Some(HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities::default(),
        ..HostCapabilities::default()
    });
    let agent_a = start_agent_runtime(cfg_a).await.unwrap();

    let mut hmd_a = MockHeadsetConn::new(TcpStream::connect(agent_a.main_tcp_addr).await.unwrap());
    hmd_a
        .send_bytes(&Prc1Preamble::new([0x21; 8]).encode_frame())
        .await;

    // 手动检查 Ch0 ConnectPeerServiceResponse 中的 device_os_type 必须为 "Windows"
    let cpsr = ConnectPeerServiceRequest {
        device_info: Some(DeviceInfo {
            device_id: "hmd_vr_test".to_owned(),
            device_name: "PICO 4 Ultra".to_owned(),
            device_os_type: "Android".to_owned(),
            device_version: "5.12.0".to_owned(),
        }),
        service_info: Some(ServiceInfo {
            service_id: "hmd_svc_a".to_owned(),
            service_name: "PICO".to_owned(),
            service_version: "2.5.6.7".to_owned(),
            service_type: ServiceType::StreamingServiceMrExternal.as_i32(),
        }),
        connection_id: "conn_vr_a".to_owned(),
        session_token: String::new(),
    };
    hmd_a
        .send_ch0(&build_connect_peer_service_request(1, &cpsr))
        .await;
    let mut saw_ch0_resp = false;
    let mut saw_ch0_alloc = false;
    while !(saw_ch0_resp && saw_ch0_alloc) {
        let f = hmd_a.recv_frame().await;
        if f.channel != CHANNEL_CH0 {
            continue;
        }
        match Ch0Packet::decode(&f.payload).unwrap() {
            Ch0Packet::Response {
                seq: 1, payload, ..
            } => {
                let decoded = ConnectPeerServiceResponse::decode(payload.as_ref()).unwrap();
                assert_eq!(decoded.device_info.unwrap().device_os_type, "Windows");
                saw_ch0_resp = true;
            }
            Ch0Packet::Request {
                cmd: CMD_PROCESS_SERVICE_REQUEST,
                seq,
                ..
            } => {
                hmd_a
                    .send_ch0(&build_allocate_switch_channel_response(seq))
                    .await;
                saw_ch0_alloc = true;
            }
            _ => {}
        }
    }
    hmd_a
        .send_ch0(&build_allocate_switch_channel_request(
            2,
            SWITCH_NAME_PICO_CONNECT,
            1,
        ))
        .await;
    hmd_a
        .send_ch0(&build_allocate_switch_channel_request(
            3,
            SWITCH_NAME_PDC,
            5,
        ))
        .await;
    let _ = hmd_a.recv_next_ch1().await; // ResetConnectPermission

    let perm_a = hmd_a.apply_permission("").await;
    let app_info_a = perm_a.app_info.expect("app_info must be populated");
    assert_eq!(app_info_a.platform_type, "win32");
    assert_eq!(
        perm_a
            .external_device_info
            .expect("external_device_info")
            .device_os_type,
        "Windows"
    );
    let perm_cfg_a: serde_json::Value = serde_json::from_str(&perm_a.config_json_string).unwrap();
    assert!(
        perm_cfg_a["game"].get("runtime").is_none(),
        "ApplyConnectPermissionResponse config_json_string must omit game.runtime"
    );

    hmd_a.send_connect_request().await;
    match hmd_a.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(ok)) => {
            assert_eq!(ok.result.unwrap().result_code, 0);
        }
        other => panic!("期望 ConnectResponse, 实际: {other:?}"),
    }
    match hmd_a.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(ev)) => {
            assert_eq!(ev.result.unwrap().result_code, -1);
        }
        other => panic!("无 Vulkan Video 时期望 UpdateGameEnvState(-1), 实际: {other:?}"),
    }

    hmd_a
        .send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::GetSteamVrStateRequest(GetSteamVrStateRequest {
                request_id: "q-novr".to_owned(),
            }),
        ))
        .await;
    match hmd_a.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::GetSteamVrStateResponse(r)) => {
            assert_eq!(r.request_id, "q-novr");
            assert_eq!(r.state, 0);
        }
        other => panic!("期望 GetSteamVrStateResponse(state=0), 实际: {other:?}"),
    }

    hmd_a
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::OperateGameEnvCheck(
            OperateGameEnvCheckEvent { operation: 1 },
        )))
        .await;
    match hmd_a.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(ev)) => {
            assert_eq!(ev.result.unwrap().result_code, -1);
        }
        other => panic!("OperateGameEnvCheck 期望回推 UpdateGameEnvState(-1), 实际: {other:?}"),
    }
    match hmd_a.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev)) => {
            assert_eq!(
                ev.steamvr_state, 0,
                "无 Vulkan Video 时下发的 UpdateSteamVRStateEvent 必须为 0"
            );
        }
        other => panic!("OperateGameEnvCheck 期望紧跟 UpdateSteamVRStateEvent(0), 实际: {other:?}"),
    }

    // 无 Vulkan Video 硬件编码能力时，电脑端启动 OpenXR 会话（0 -> 1）绝不能下发 UpdateSteamVRStateEvent(2)
    let openxr_sock_a = agent_a.runtime_paths.openxr_socket();
    let xr_client_a = tokio::task::spawn_blocking(move || {
        let stream = std::os::unix::net::UnixStream::connect(&openxr_sock_a).unwrap();
        let mut client = RenderIpcClient::new(stream);
        let _ = client
            .call(
                &RenderHandshakeRequest {
                    client_version: IpcVersion::CURRENT,
                    application_name: "no-vk-video-client".to_owned(),
                    attach_client_token: None,
                },
                &[],
            )
            .unwrap();
        let _ = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0x33; 16],
                },
                &[],
            )
            .unwrap();
        client
    })
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), hmd_a.recv_next_ch1())
            .await
            .is_err(),
        "无 Vulkan Video 能力时 CreateSession (0 -> 1) 不得向头显推送 UpdateSteamVRStateEvent(2)"
    );
    drop(xr_client_a);
    drop(hmd_a);
    agent_a.shutdown().await;

    // -------------------------------------------------------------------------
    // Part B & C: 具备 Vulkan Video 时解锁头显 VR 入口 + PC OpenXR 0->1 自动切入 VR、1->0 自动切回桌面
    // -------------------------------------------------------------------------
    let tmp_b = tempfile::tempdir().unwrap();
    let mut cfg_b = test_runtime_config(&tmp_b);
    cfg_b.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: false,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg_b.host_capabilities_override = Some(HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    });
    let openxr_sock = cfg_b.runtime_paths.openxr_socket();
    let agent_b = start_agent_runtime(cfg_b).await.unwrap();

    let mut hmd_b = MockHeadsetConn::new(TcpStream::connect(agent_b.main_tcp_addr).await.unwrap());
    hmd_b
        .send_bytes(&Prc1Preamble::new([0x22; 8]).encode_frame())
        .await;
    hmd_b.complete_ch0_handshake("hmd_svc_b", 5).await;
    let perm_b = hmd_b.apply_permission("").await;
    assert_eq!(perm_b.app_info.unwrap().platform_type, "win32");

    hmd_b.send_connect_request().await;
    match hmd_b.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(ok)) => {
            assert_eq!(ok.result.unwrap().result_code, 0);
        }
        other => panic!("期望 ConnectResponse, 实际: {other:?}"),
    }
    match hmd_b.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(ev)) => {
            assert_eq!(
                ev.result.unwrap().result_code,
                0,
                "具备 Vulkan Video 时授权连接必须上报 UpdateGameEnvState(Success=0)"
            );
        }
        other => panic!("期望 UpdateGameEnvState(0), 实际: {other:?}"),
    }

    // 头显查询 GetSteamVRStateRequest -> 返回 state=1 并主动推送 UpdateSteamVRStateEvent(1)
    hmd_b
        .send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::GetSteamVrStateRequest(GetSteamVrStateRequest {
                request_id: "q-vr-1".to_owned(),
            }),
        ))
        .await;
    match hmd_b.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::GetSteamVrStateResponse(r)) => {
            assert_eq!(r.request_id, "q-vr-1");
            assert_eq!(r.state, 1);
        }
        other => panic!("期望 GetSteamVrStateResponse(state=1), 实际: {other:?}"),
    }
    match hmd_b.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev)) => {
            assert_eq!(ev.steamvr_state, 1);
        }
        other => panic!("期望紧跟主动推送 UpdateSteamVRStateEvent(1), 实际: {other:?}"),
    }

    // 头显触发 OperateGameEnvCheckEvent -> 回推 UpdateGameEnvState(0) + UpdateSteamVRStateEvent(1)
    hmd_b
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::OperateGameEnvCheck(
            OperateGameEnvCheckEvent { operation: 1 },
        )))
        .await;
    match hmd_b.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(ev)) => {
            assert_eq!(ev.result.unwrap().result_code, 0);
        }
        other => panic!("期望 UpdateGameEnvState(0), 实际: {other:?}"),
    }
    match hmd_b.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev)) => {
            assert_eq!(ev.steamvr_state, 1);
        }
        other => panic!("期望 UpdateSteamVRStateEvent(1), 实际: {other:?}"),
    }

    // Case 1: PC 端创建首个 OpenXR 会话 (0 -> 1) -> 自动向头显推送 UpdateSteamVRStateEvent(2)；
    // 1 -> 2 与 2 -> 1 期间保持不误退；DestroySession 触发 1 -> 0 -> 自动回推 UpdateSteamVRStateEvent(1)
    let sock_1 = openxr_sock.clone();
    let (s1_id, s2_id, mut xr_client_1) = tokio::task::spawn_blocking(move || {
        let stream = std::os::unix::net::UnixStream::connect(&sock_1).unwrap();
        let mut client = RenderIpcClient::new(stream);
        let _ = client
            .call(
                &RenderHandshakeRequest {
                    client_version: IpcVersion::CURRENT,
                    application_name: "auto-vr-test-1".to_owned(),
                    attach_client_token: None,
                },
                &[],
            )
            .unwrap();
        let (s1, _) = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0x11; 16],
                },
                &[],
            )
            .unwrap();
        let (s2, _) = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0x11; 16],
                },
                &[],
            )
            .unwrap();
        (s1.session_id, s2.session_id, client)
    })
    .await
    .unwrap();

    match hmd_b.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev)) => {
            assert_eq!(
                ev.steamvr_state, 2,
                "PC OpenXR 0 -> 1 必须自动向头显推送 UpdateSteamVRStateEvent(2)"
            );
        }
        other => panic!("期望自动推送 UpdateSteamVRStateEvent(2), 实际: {other:?}"),
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(80), hmd_b.recv_next_ch1())
            .await
            .is_err(),
        "OpenXR 1 -> 2 不应重复推送 UpdateSteamVRStateEvent"
    );

    // 销毁第 2 个会话 (2 -> 1)：不应提前退出 VR
    xr_client_1 = tokio::task::spawn_blocking(move || {
        xr_client_1
            .call(&DestroySessionRequest { session_id: s2_id }, &[])
            .unwrap();
        xr_client_1
    })
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(80), hmd_b.recv_next_ch1())
            .await
            .is_err(),
        "OpenXR 2 -> 1 仍有活跃会话，不应退出 VR"
    );

    // 销毁最后 1 个会话 (1 -> 0)：处于 Ready(2) 时自动回推 UpdateSteamVRStateEvent(1)
    tokio::task::spawn_blocking(move || {
        xr_client_1
            .call(&DestroySessionRequest { session_id: s1_id }, &[])
            .unwrap();
    })
    .await
    .unwrap();
    match hmd_b.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev)) => {
            assert_eq!(
                ev.steamvr_state, 1,
                "PC OpenXR 1 -> 0 必须自动重置回 UpdateSteamVRStateEvent(1)"
            );
        }
        other => panic!("期望自动回推 UpdateSteamVRStateEvent(1), 实际: {other:?}"),
    }

    // Case 2: PC OpenXR 0 -> 1 触发 UpdateSteamVRStateEvent(2) -> 头显发 StartSteamVRStreamingRequest 进入 VrStereo ->
    // OpenXR 进程直接断开连接 (ClientDisconnected 触发 1 -> 0) -> 自动下发 Transition(0) + UpdateSteamVRStateEvent(1) 切回桌面
    let sock_2 = openxr_sock.clone();
    let xr_client_2 = tokio::task::spawn_blocking(move || {
        let stream = std::os::unix::net::UnixStream::connect(&sock_2).unwrap();
        let mut client = RenderIpcClient::new(stream);
        let _ = client
            .call(
                &RenderHandshakeRequest {
                    client_version: IpcVersion::CURRENT,
                    application_name: "auto-vr-test-2".to_owned(),
                    attach_client_token: None,
                },
                &[],
            )
            .unwrap();
        let _ = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0x22; 16],
                },
                &[],
            )
            .unwrap();
        client
    })
    .await
    .unwrap();

    match hmd_b.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev)) => {
            assert_eq!(ev.steamvr_state, 2);
        }
        other => panic!("期望第二次 0 -> 1 自动推送 UpdateSteamVRStateEvent(2), 实际: {other:?}"),
    }

    hmd_b
        .send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
                request_id: "auto-vr-start".to_owned(),
            }),
        ))
        .await;
    let mut got_vr_param = false;
    let mut got_vr_resp = false;
    let mut got_state_3 = false;
    while !(got_vr_param && got_vr_resp && got_state_3) {
        match hmd_b.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
                assert_eq!(r.action_type, SessionActionType::SteamVr.as_i32());
                got_vr_param = true;
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::StartSteamVrStreamingResponse(r)) => {
                assert_eq!(r.result.unwrap().result_code, 0);
                got_vr_resp = true;
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                if ev.steamvr_state == 3 =>
            {
                got_state_3 = true;
            }
            _ => {}
        }
    }
    assert_eq!(
        agent_b.state_rx.borrow().streaming_telemetry.mode,
        ActiveStreamingMode::VrStereo
    );

    // 模拟 OpenXR 应用进程退出（关闭 Unix socket -> ClientDisconnected: 1 -> 0）
    drop(xr_client_2);

    let mut got_exit_transition = false;
    let mut got_exit_standby = false;
    while !(got_exit_transition && got_exit_standby) {
        match hmd_b.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
                assert_eq!(r.action_type, SessionActionType::Transition.as_i32());
                assert!(r.session_param.unwrap().video_tracks.is_empty());
                got_exit_transition = true;
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                if ev.steamvr_state == 1 =>
            {
                got_exit_standby = true;
            }
            _ => {}
        }
    }
    assert_eq!(
        agent_b.state_rx.borrow().streaming_telemetry.mode,
        ActiveStreamingMode::Idle
    );

    // Case 3: 纯键鼠反控会话（is_only_km_reverse_control = true）下，即使宿主机具备 Vulkan Video，
    // 电脑端启动 OpenXR 会话（0 -> 1）也不得向头显推送 UpdateSteamVRStateEvent(2)
    drop(hmd_b);
    let mut hmd_km = MockHeadsetConn::new(TcpStream::connect(agent_b.main_tcp_addr).await.unwrap());
    hmd_km
        .send_bytes(&Prc1Preamble::new([0x23; 8]).encode_frame())
        .await;
    hmd_km.complete_ch0_handshake("hmd_svc_km", 5).await;
    let _ = hmd_km.apply_permission("").await;
    hmd_km
        .send_ch1(&Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(
            Box::new(ConnectToExternalDeviceRequest {
                external_device_info: None,
                connection_type: ConnectionType::Tcp.as_i32(),
                local_address: "127.0.0.1".to_owned(),
                peer_address: "127.0.0.1".to_owned(),
                is_only_km_reverse_control: true,
                hmd_device_info: Some(DeviceInfo {
                    device_id: "hmd_dev_km".to_owned(),
                    device_name: "PICO 4 Ultra".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "5.12.0".to_owned(),
                }),
                app_info: None,
            }),
        )))
        .await;
    let _ = hmd_km.recv_next_ch1().await; // ConnectResponse
    let _ = hmd_km.recv_next_ch1().await; // UpdateGameEnvState

    let sock_km = openxr_sock.clone();
    let xr_client_km = tokio::task::spawn_blocking(move || {
        let stream = std::os::unix::net::UnixStream::connect(&sock_km).unwrap();
        let mut client = RenderIpcClient::new(stream);
        let _ = client
            .call(
                &RenderHandshakeRequest {
                    client_version: IpcVersion::CURRENT,
                    application_name: "km-only-guard-test".to_owned(),
                    attach_client_token: None,
                },
                &[],
            )
            .unwrap();
        let _ = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0x44; 16],
                },
                &[],
            )
            .unwrap();
        client
    })
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), async {
            loop {
                if let Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev)) =
                    hmd_km.recv_next_ch1().await
                {
                    return ev.steamvr_state;
                }
            }
        })
        .await
        .is_err(),
        "纯键鼠反控会话（km_reverse_control_only）下 CreateSession 不得推送 UpdateSteamVRStateEvent"
    );
    drop(xr_client_km);
    drop(hmd_km);

    agent_b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_probe_accepts_pre_handshake_keepalive_and_guards_same_account_active_session() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::SameAccount,
        account_user_id: Some("owner_uid_2026".to_owned()),
        confirm_wireless_connect: false,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    let agent = start_agent_runtime(cfg).await.unwrap();

    // 1) 真头显 S01_r01 顺序：建连后先发 Ch0 CMD_KEEP_ALIVE (3001) 与 CMD_CLOCK_SYNC (3002)，再发 CMD_CONNECT_PEER_SERVICE (101)
    let tcp1 = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd1 = MockHeadsetConn::new(tcp1);
    hmd1.send_ch0(&pico_protocol::ch0::build_keep_alive_request(
        900,
        &KeepAliveMessage {
            timestamp_ms: 1_700_000_000_000,
            service_id: "hmd_owner_01".to_owned(),
            connection_id: String::new(),
            service_version: pico_protocol::messages::DEFAULT_SERVICE_VERSION.to_owned(),
        },
    ))
    .await;
    let ka_resp_frame = tokio::time::timeout(Duration::from_secs(2), hmd1.recv_frame())
        .await
        .expect("握手前 CMD_KEEP_ALIVE 必须被独立预检正常回复，绝不可误断开真头显");
    assert_eq!(ka_resp_frame.channel, CHANNEL_CH0);
    assert!(matches!(
        Ch0Packet::decode(&ka_resp_frame.payload).unwrap(),
        Ch0Packet::Response {
            seq: 900,
            error_code: 0,
            ..
        }
    ));

    hmd1.send_ch0(&build_clock_sync_request(
        901,
        &ClockSyncRequest {
            seq: 901,
            client_send_us: 123_456,
        },
    ))
    .await;
    let cs_resp_frame = tokio::time::timeout(Duration::from_secs(2), hmd1.recv_frame())
        .await
        .expect("握手前 CMD_CLOCK_SYNC 必须被独立预检正常回复");
    assert_eq!(cs_resp_frame.channel, CHANNEL_CH0);
    assert!(matches!(
        Ch0Packet::decode(&cs_resp_frame.payload).unwrap(),
        Ch0Packet::Response {
            seq: 901,
            error_code: 0,
            ..
        }
    ));

    // 随后同一连接正常完成 Ch0 握手 + SameAccount 鉴权进入 AuthorizedSession
    hmd1.complete_ch0_handshake("hmd_owner_01", 2).await;
    let perm1 = hmd1.apply_permission("owner_uid_2026").await;
    assert_eq!(perm1.result.unwrap().result_code, 0);
    assert_eq!(perm1.state_type, PicoConnectState::Idle.as_i32());
    hmd1.send_connect_request().await;
    let _ = hmd1.recv_next_ch1().await; // ConnectResponse
    let _ = hmd1.recv_next_ch1().await; // UpdateGameEnvState
    let gen1 = agent.media_gate.current_authorized_gen();
    assert!(gen1 > 0);

    // 2) 攻击者伪造同一 service_id 但携带错误 SameAccount token -> 预检直接回 err=-1, state_type=Connected 并关闭，绝不踢掉 hmd1
    {
        let tcp_bad = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
        let mut bad = MockHeadsetConn::new(tcp_bad);
        bad.complete_ch0_handshake("hmd_owner_01", 2).await;
        let bad_resp = bad.apply_permission("wrong_uid").await;
        assert_eq!(bad_resp.result.unwrap().result_code, -1);
        assert_eq!(bad_resp.state_type, PicoConnectState::Connected.as_i32());
        assert_eq!(
            agent.media_gate.current_authorized_gen(),
            gen1,
            "SameAccount 校验失败的伪造同 service_id 连接绝不得掐断活跃会话"
        );
    }

    // 3) 同账号另一台陌生头显（不同 service_id 与 device_id）连入 -> 预检如实回报 Connected，再发 ConnectRequest 回 INVALID_PEER_CONNECT_STATE，不踢掉 hmd1
    {
        let tcp_other = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
        let mut other = MockHeadsetConn::new(tcp_other);
        other.complete_ch0_handshake("hmd_other_02", 2).await;
        other
            .send_ch1(&Ch1EventEnvelope::PreAuth(
                PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
                    device_info: Some(DeviceInfo {
                        device_id: "hmd_dev_other_02".to_owned(),
                        device_name: "Other PICO".to_owned(),
                        device_os_type: "Android".to_owned(),
                        device_version: "6.3.1".to_owned(),
                    }),
                    connection_type: ConnectionType::Tcp.as_i32(),
                    token: "owner_uid_2026".to_owned(),
                }),
            ))
            .await;
        match other.recv_next_ch1().await {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(resp)) => {
                assert_eq!(resp.result.unwrap().result_code, 0);
                assert_eq!(resp.state_type, PicoConnectState::Connected.as_i32());
            }
            other_ev => {
                panic!("期望 ApplyConnectPermissionResponse(Connected)，实际: {other_ev:?}")
            }
        }
        other.send_connect_request().await;
        match other.recv_next_ch1().await {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(resp)) => {
                assert_eq!(
                    resp.result.unwrap().result_code,
                    pico_protocol::messages::RESULT_CODE_INVALID_PEER_CONNECT_STATE
                );
                assert_eq!(resp.state_type, PicoConnectState::Connected.as_i32());
            }
            other_ev => {
                panic!("期望 ConnectResponse(INVALID_PEER_CONNECT_STATE)，实际: {other_ev:?}")
            }
        }
        assert_eq!(
            agent.media_gate.current_authorized_gen(),
            gen1,
            "其他头显查询状态或发 ConnectRequest 绝不得打断当前活跃会话"
        );
    }

    // 4) 同一台已鉴权头显（hmd_owner_01 + 正确 owner_uid_2026）重连 -> 合法接管并清理旧 gen1
    let tcp_reconn = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut reconn = MockHeadsetConn::new(tcp_reconn);
    reconn.complete_ch0_handshake("hmd_owner_01", 2).await;
    let reconn_perm = reconn.apply_permission("owner_uid_2026").await;
    assert_eq!(reconn_perm.result.unwrap().result_code, 0);
    assert_eq!(reconn_perm.state_type, PicoConnectState::Idle.as_i32());
    assert_eq!(
        agent.media_gate.current_authorized_gen(),
        0,
        "同设备通过 SameAccount Ch1 鉴权重连后应接管并撤销旧 gen1"
    );

    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proton_probe_vr_exit_deadlock_stop_steamvr_and_vr_disconnect_e2e() {
    let _gpu_guard = PROTOCOL_E2E_GPU_LOCK.lock().await;
    use pico_agent::gui_ipc::{read_control_frame, write_control_frame};
    use pico_ipc::control::{
        ActiveStreamingMode, ConnectionStateView, ControlClientMessage, ControlCommand,
        ControlHandshake, ControlServerMessage, DiagnosticLogLevel,
    };
    use pico_ipc::render::{
        CreateSessionRequest, DestroySessionRequest, RenderHandshakeRequest, RenderIpcClient,
    };
    use pico_protocol::messages::{
        LaunchSteamVrRequest, RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM, SessionActionType,
        SetStreamingSessionParamResponse, StartSteamVrStreamingRequest, SteamVrState,
        StopSteamVrStreamingRequest, TrackDirection, VR_EYE_TRACK_LEFT, VR_EYE_TRACK_RIGHT,
    };
    use tokio::net::UnixStream;

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: false,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg.host_capabilities_override = Some(HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc10Bit],
            vulkan_external_memory_dma_buf: true,
            vulkan_external_memory_opaque_fd: true,
            vulkan_external_semaphore_fd: true,
        },
        ..HostCapabilities::default()
    });
    let openxr_sock = cfg.runtime_paths.openxr_socket();
    let gui_sock = cfg.runtime_paths.gui_socket();
    let agent = start_agent_runtime(cfg).await.unwrap();

    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_vr_deadlock_e2e", 2).await;
    let _ = hmd.apply_permission("").await;
    hmd.send_connect_request().await;
    let _ = hmd.recv_next_ch1().await; // ConnectResponse(Connected)
    let _ = hmd.recv_next_ch1().await; // UpdateGameEnvState(Success)

    // -------------------------------------------------------------------------
    // 1) 实机 22:39:10 全链路复现（真实 openxr.sock + 真实 TCP）：
    //    Proton 预检进程建/毁会话（9ms）后 socket 仍短暂保持 -> 宽限期内头显发 StartSteamVRStreamingRequest
    //    -> 预检进程关闭 socket (ClientDisconnected) 且无新游戏会话 -> 自动下发 Transition + Standby(1) 回桌面！
    // -------------------------------------------------------------------------
    let sock_1 = openxr_sock.clone();
    let probe_client = tokio::task::spawn_blocking(move || {
        let stream = std::os::unix::net::UnixStream::connect(&sock_1).unwrap();
        let mut client = RenderIpcClient::new(stream);
        let _ = client
            .call(
                &RenderHandshakeRequest {
                    client_version: IpcVersion::CURRENT,
                    application_name: "proton-vr-registry-probe".to_owned(),
                    attach_client_token: None,
                },
                &[],
            )
            .unwrap();
        let created = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0x41; 16],
                },
                &[],
            )
            .unwrap();
        let _ = client
            .call(
                &DestroySessionRequest {
                    session_id: created.0.session_id,
                },
                &[],
            )
            .unwrap();
        client
    })
    .await
    .unwrap();

    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev)) => {
            assert_eq!(ev.steamvr_state, SteamVrState::Ready.as_i32());
        }
        other => panic!("期望收到 UpdateSteamVRStateEvent(Ready=2)，实际: {other:?}"),
    }

    // 宽限期内头显响应 Ready(2) 发来 StartSteamVRStreamingRequest
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "e2e_probe_grace_start".to_owned(),
        }),
    ))
    .await;
    let mut got_vr_param = false;
    let mut got_vr_resp = false;
    let mut got_state_3 = false;
    while !(got_vr_param && got_vr_resp && got_state_3) {
        match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::SteamVr.as_i32() =>
            {
                got_vr_param = true;
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::StartSteamVrStreamingResponse(r)) => {
                assert_eq!(r.result.unwrap().result_code, 0);
                got_vr_resp = true;
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                if ev.steamvr_state == SteamVrState::Streaming.as_i32() =>
            {
                got_state_3 = true;
            }
            _ => {}
        }
    }
    assert_eq!(
        agent.state_rx.borrow().streaming_telemetry.mode,
        ActiveStreamingMode::VrStereo
    );

    // 预检进程退出（关闭 openxr.sock）且无后续 VRChat 会话接入 -> 立刻自动下发 Transition + Standby(1)
    drop(probe_client);
    let mut got_transition = false;
    let mut got_standby = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !(got_transition && got_standby) {
            match hmd.recv_next_ch1().await {
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                    if r.action_type == SessionActionType::Transition.as_i32()
                        && r.session_param
                            .as_ref()
                            .is_some_and(|sp| sp.video_tracks.is_empty()) =>
                {
                    got_transition = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                    if ev.steamvr_state == SteamVrState::Standby.as_i32() =>
                {
                    got_standby = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("Proton 预检断连后必须在 3s 内自动下发 Transition + UpdateSteamVRState(1) 切回桌面");
    assert_eq!(
        agent.state_rx.borrow().streaming_telemetry.mode,
        ActiveStreamingMode::Idle
    );

    // -------------------------------------------------------------------------
    // 2) 反向竞态：客户端已断连回到 Standby(1) 后，头显在途迟到 StartSteamVRStreamingRequest -> 必须拒绝并回推 Standby(1)
    // -------------------------------------------------------------------------
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "e2e_stale_start".to_owned(),
        }),
    ))
    .await;
    let mut got_reject_resp = false;
    let mut got_reject_standby = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !(got_reject_resp && got_reject_standby) {
            match hmd.recv_next_ch1().await {
                Ch1EventEnvelope::Auth(AuthCh1Event::StartSteamVrStreamingResponse(r))
                    if r.request_id == "e2e_stale_start" =>
                {
                    assert_eq!(
                        r.result.unwrap().result_code,
                        RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM
                    );
                    got_reject_resp = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                    if ev.steamvr_state == SteamVrState::Standby.as_i32() =>
                {
                    got_reject_standby = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                    if r.action_type == SessionActionType::SteamVr.as_i32() =>
                {
                    panic!("0 活跃会话且无宽限客户端时绝不得下发 SteamVr 建轨请求");
                }
                _ => {}
            }
        }
    })
    .await
    .expect("迟到 StartSteamVRStreamingRequest 必须返回错误响应并回推 Standby(1)");
    assert_eq!(
        agent.state_rx.borrow().streaming_telemetry.mode,
        ActiveStreamingMode::Idle
    );

    // -------------------------------------------------------------------------
    // 3) 真实 VR 推流态下头显发 StopSteamVRStreamingRequest（42B）退出 VR：
    //    完成 SetStreamingSessionParamResponse(SteamVr) 拉起真实 vr_worker 并确认 TCP 已收到实拍 Ch 5/7 帧后，
    //    再发 StopSteamVRStreamingRequest -> 按序下发 Transition -> StopSteamVRStreamingResponse -> Standby(1)，
    //    且 Transition 之后 TCP 流上绝不再倒灌任何旧 Ch 3/5/7 媒体帧！
    // -------------------------------------------------------------------------
    let build_hmd_vr_session_param_resp =
        |req: pico_protocol::messages::SetStreamingSessionParamRequest| {
            let mut sp = req.session_param.unwrap();
            for at in &mut sp.audio_tracks {
                if let Some(tp) = &mut at.transport
                    && tp.direction == TrackDirection::Send.as_i32()
                {
                    tp.direction = TrackDirection::Recv.as_i32();
                    tp.channel_id = 3;
                }
            }
            for vt in &mut sp.video_tracks {
                if let Some(tp) = &mut vt.transport {
                    tp.direction = TrackDirection::Recv.as_i32();
                    tp.channel_id = if vt.display_or_eye_name == VR_EYE_TRACK_LEFT {
                        5
                    } else if vt.display_or_eye_name == VR_EYE_TRACK_RIGHT {
                        7
                    } else {
                        5
                    };
                }
            }
            SetStreamingSessionParamResponse {
                request_id: req.request_id,
                action_type: req.action_type,
                session_param: Some(sp),
            }
        };

    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::LaunchSteamVrRequest(
        LaunchSteamVrRequest {
            request_id: "e2e_launch_for_stop".to_owned(),
        },
    )))
    .await;
    let _ = hmd.recv_next_ch1().await; // LaunchSteamVrResponse
    let _ = hmd.recv_next_ch1().await; // UpdateSteamVrState(2)
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "e2e_start_for_stop".to_owned(),
        }),
    ))
    .await;
    let mut stop_vr_param_req = None;
    let mut stop_got_streaming = false;
    while !(stop_vr_param_req.is_some() && stop_got_streaming) {
        match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::SteamVr.as_i32() =>
            {
                stop_vr_param_req = Some(*r);
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                if ev.steamvr_state == SteamVrState::Streaming.as_i32() =>
            {
                stop_got_streaming = true;
            }
            _ => {}
        }
    }
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(build_hmd_vr_session_param_resp(
            stop_vr_param_req.unwrap(),
        ))),
    ))
    .await;
    // 等待真实 vr_worker 在 TCP 上真正推来至少一对 Ch 5 + Ch 7 媒体帧，证明 media_tx / writer_task 正在活跃推流
    let mut saw_live_l = false;
    let mut saw_live_r = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !(saw_live_l && saw_live_r) {
            let f = hmd.recv_frame().await;
            if f.channel == 5 {
                saw_live_l = true;
            } else if f.channel == 7 {
                saw_live_r = true;
            }
        }
    })
    .await
    .expect(
        "完成 SetStreamingSessionParamResponse(SteamVr) 后必须收到真实 vr_worker 的 Ch 5/7 媒体帧",
    );

    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StopSteamVrStreamingRequest(StopSteamVrStreamingRequest {
            request_id: "sQwcu2qR".to_owned(),
        }),
    ))
    .await;
    let mut stop_seq = Vec::new();
    let mut saw_stop_transition = false;
    let mut leaked_media_after_stop = Vec::<u8>::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while stop_seq.len() < 3 {
            let f = hmd.recv_frame().await;
            if f.channel == 3 || f.channel == 5 || f.channel == 7 {
                if saw_stop_transition {
                    leaked_media_after_stop.push(f.channel);
                }
                continue;
            }
            if f.channel == pico_protocol::frame::CHANNEL_DEFAULT_PICO_CONNECT
                && let Ok(env) = pico_protocol::ch1::decode_ch1_event(&f.payload)
            {
                match env {
                    Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                        if r.action_type == SessionActionType::Transition.as_i32() =>
                    {
                        saw_stop_transition = true;
                        stop_seq.push("Transition");
                    }
                    Ch1EventEnvelope::Auth(AuthCh1Event::StopSteamVrStreamingResponse(r))
                        if r.request_id == "sQwcu2qR"
                            && r.result.as_ref().is_some_and(|res| res.result_code == 0) =>
                    {
                        stop_seq.push("StopSteamVRStreamingResponse");
                    }
                    Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                        if ev.steamvr_state == SteamVrState::Standby.as_i32() =>
                    {
                        stop_seq.push("Standby");
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("头显发 StopSteamVRStreamingRequest 后必须收到完整退 VR 三帧");
    assert_eq!(
        stop_seq,
        vec!["Transition", "StopSteamVRStreamingResponse", "Standby"]
    );
    // 再静默观察 250ms，确保 media_rx 中积压的旧 VR 帧已被媒体世代门控全部丢弃、绝不倒灌
    let quiet_stop_deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    while let Some(rem) = quiet_stop_deadline.checked_duration_since(tokio::time::Instant::now()) {
        match tokio::time::timeout(rem, hmd.recv_frame()).await {
            Ok(f) if f.channel == 3 || f.channel == 5 || f.channel == 7 => {
                leaked_media_after_stop.push(f.channel);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        leaked_media_after_stop.is_empty(),
        "StopSteamVRStreamingRequest 发出 Transition 后绝不得再收到旧媒体帧，实收通道: {leaked_media_after_stop:?}"
    );

    // -------------------------------------------------------------------------
    // 4) 真实 VR 推流态下 PC 端主动断开（GUI DisconnectActiveSession）->
    //    完成 SetStreamingSessionParamResponse(SteamVr) 拉起真实 vr_worker 并确认 Ch 5/7 活跃推流后再断开，
    //    必须先拆 VR 轨 + Standby(1) 再发 DisconnectFromPeerDeviceRequest + UpdateDeviceStateEvent(Idle) 退回 Ch1Idle，
    //    且 Transition / DisconnectRequest 之后 TCP 流上绝不再倒灌任何旧 Ch 3/5/7 媒体帧！
    // -------------------------------------------------------------------------
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::LaunchSteamVrRequest(
        LaunchSteamVrRequest {
            request_id: "e2e_launch_for_disc".to_owned(),
        },
    )))
    .await;
    let _ = hmd.recv_next_ch1().await;
    let _ = hmd.recv_next_ch1().await;
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "e2e_start_for_disc".to_owned(),
        }),
    ))
    .await;
    let mut disc_vr_param_req = None;
    let mut disc_got_streaming = false;
    while !(disc_vr_param_req.is_some() && disc_got_streaming) {
        match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::SteamVr.as_i32() =>
            {
                disc_vr_param_req = Some(*r);
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                if ev.steamvr_state == SteamVrState::Streaming.as_i32() =>
            {
                disc_got_streaming = true;
            }
            _ => {}
        }
    }
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(build_hmd_vr_session_param_resp(
            disc_vr_param_req.unwrap(),
        ))),
    ))
    .await;
    let mut saw_disc_l = false;
    let mut saw_disc_r = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !(saw_disc_l && saw_disc_r) {
            let f = hmd.recv_frame().await;
            if f.channel == 5 {
                saw_disc_l = true;
            } else if f.channel == 7 {
                saw_disc_r = true;
            }
        }
    })
    .await
    .expect("断开前必须确认真实 vr_worker 已在 TCP 上推送 Ch 5/7 媒体帧");

    let gui_stream = UnixStream::connect(&gui_sock).await.unwrap();
    let (mut gui_r, mut gui_w) = gui_stream.into_split();
    write_control_frame(
        &mut gui_w,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }),
    )
    .await
    .unwrap();
    let _: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
    write_control_frame(
        &mut gui_w,
        &ControlClientMessage::Request {
            request_id: 909,
            command: ControlCommand::DisconnectActiveSession,
        },
    )
    .await
    .unwrap();
    loop {
        if let ControlServerMessage::Response {
            request_id: 909,
            result,
        } = read_control_frame(&mut gui_r).await.unwrap()
        {
            assert!(result.is_ok());
            break;
        }
    }

    let mut disc_seq = Vec::new();
    let mut saw_disc_transition = false;
    let mut leaked_media_after_disc = Vec::<u8>::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while disc_seq.len() < 4 {
            let f = hmd.recv_frame().await;
            if f.channel == 3 || f.channel == 5 || f.channel == 7 {
                if saw_disc_transition {
                    leaked_media_after_disc.push(f.channel);
                }
                continue;
            }
            if f.channel == pico_protocol::frame::CHANNEL_DEFAULT_PICO_CONNECT
                && let Ok(env) = pico_protocol::ch1::decode_ch1_event(&f.payload)
            {
                match env {
                    Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                        if r.action_type == SessionActionType::Transition.as_i32() =>
                    {
                        saw_disc_transition = true;
                        disc_seq.push("Transition");
                    }
                    Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
                        if ev.steamvr_state == SteamVrState::Standby.as_i32() =>
                    {
                        disc_seq.push("Standby");
                    }
                    Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(_)) => {
                        disc_seq.push("DisconnectRequest");
                    }
                    Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(ev))
                        if ev.state_type == PicoConnectState::Idle.as_i32() =>
                    {
                        disc_seq.push("UpdateDeviceStateIdle");
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("VrStereo 态主动断开必须依次发出 Transition -> Standby(1) -> DisconnectRequest -> UpdateDeviceState(Idle)");
    assert_eq!(
        disc_seq,
        vec![
            "Transition",
            "Standby",
            "DisconnectRequest",
            "UpdateDeviceStateIdle"
        ]
    );
    let quiet_disc_deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    while let Some(rem) = quiet_disc_deadline.checked_duration_since(tokio::time::Instant::now()) {
        match tokio::time::timeout(rem, hmd.recv_frame()).await {
            Ok(f) if f.channel == 3 || f.channel == 5 || f.channel == 7 => {
                leaked_media_after_disc.push(f.channel);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        leaked_media_after_disc.is_empty(),
        "VrStereo 态主动断开回 Ch1Idle 后绝不得再收到旧媒体帧，实收通道: {leaked_media_after_disc:?}"
    );
    assert_eq!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::Ch1Idle
    );

    agent.shutdown().await;
}
