use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::BytesMut;
use ksni::{MenuItem, Tray};
use pico_agent::audio::{AUDIO_PCM_10MS_BYTES, AudioError, AudioIoBackend};
use pico_agent::connection_slot::VirtualDisplayCleanup;
use pico_agent::daemon_core::{GuiLaunchSpec, HostConfigStore};
use pico_agent::gui_ipc::{read_control_frame, write_control_frame};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};
use pico_agent::tray::{KsniTrayBackend, PicoAgentKsniTray, TrayBackend, TrayMenuSnapshot};
use pico_ipc::control::{
    AudioOutputMode, ChromaHistoryColor, ColorMode, ConnectionStateView, ControlClientMessage,
    ControlCommand, ControlHandshake, ControlServerMessage, DiagnosticFrame, DiagnosticLogLevel,
    FaceTrackingPreset, HostCapabilities, OpenXrRuntimeChoice, StreamingSettings, VerificationMode,
    VideoAndMemoryCapabilities, VideoCodecCapability, VideoEncoderBackendKind, VirtualDisplayDesc,
    VstChromaKey,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::shm::{PoseFrameData, TrackingShmReader};
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;
use pico_protocol::ch0::{
    CMD_CLOCK_SYNC, CMD_KEEP_ALIVE, CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PDC,
    SWITCH_NAME_PICO_CONNECT, build_allocate_switch_channel_request,
    build_allocate_switch_channel_response, build_clock_sync_request, build_clock_sync_response,
    build_connect_peer_service_request, build_keep_alive_response, decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::config::{HostConnectPolicy, encode_full_wire_config_for_mode};
use pico_protocol::discovery::ManualIpProbe;
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, CHANNEL_PREAMBLE, MuxFrame, Prc1Preamble,
    encode_mux_frame_bytes, try_decode_mux_frame,
};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ApplyConnectPermissionRequest, CancelWifiConnectConfirmRequest,
    ChangeConfigEvent, ClockSyncRequest, CloseDisplayRequest, ConnectPeerServiceRequest,
    ConnectToExternalDeviceRequest, ConnectionType, DeviceInfo, DisconnectFromPeerDeviceRequest,
    DisplayResolution, DynamicCommandEvent, InputDeviceEvent, KeepAliveMessage, PchActiveEvent,
    PicoConnectState, RESULT_CODE_INIT_CONNECT_PERMISSION, RESULT_CODE_INVALID_PEER_CONNECT_STATE,
    ServiceInfo, ServiceType, SetDisplayResolutionRequest,
};
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::oneshot;

#[path = "common/in_memory_vdisp.rs"]
mod in_memory_vdisp;

#[derive(Debug, Default)]
struct MockAudioBackend {
    virtual_mic_writes: Arc<Mutex<Vec<Vec<u8>>>>,
    stop_count: Arc<Mutex<u32>>,
}

impl AudioIoBackend for MockAudioBackend {
    fn is_available(&self) -> bool {
        true
    }
    fn stop_streams(&mut self) {
        *self.stop_count.lock().unwrap() += 1;
    }
    fn push_virtual_mic_pcm(&mut self, pcm_s16le: &[u8]) -> Result<(), AudioError> {
        self.virtual_mic_writes
            .lock()
            .unwrap()
            .push(pcm_s16le.to_vec());
        Ok(())
    }
}

#[derive(Debug, Default)]
struct MockVirtualDisplayTracker {
    created: Mutex<Vec<String>>,
    closed: Mutex<Vec<String>>,
    torndown: Mutex<Vec<String>>,
}

impl VirtualDisplayCleanup for MockVirtualDisplayTracker {
    fn on_virtual_display_created(&self, desc: &VirtualDisplayDesc) {
        self.created.lock().unwrap().push(desc.display_id.clone());
    }
    fn on_virtual_display_closed(&self, display_id: &str) {
        self.closed.lock().unwrap().push(display_id.to_owned());
    }
    fn on_session_teardown(&self, display_ids: &[String]) {
        self.torndown
            .lock()
            .unwrap()
            .extend(display_ids.iter().cloned());
    }
}

#[derive(Debug, Default)]
struct MockTrayBackend {
    history: Arc<Mutex<Vec<TrayMenuSnapshot>>>,
}

impl TrayBackend for MockTrayBackend {
    fn is_host_registered(&self) -> bool {
        true
    }
    fn update_menu(&mut self, snapshot: &TrayMenuSnapshot) {
        self.history.lock().unwrap().push(snapshot.clone());
    }
}

struct MockHeadsetConn {
    stream: TcpStream,
    buf: BytesMut,
}

impl MockHeadsetConn {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            buf: BytesMut::with_capacity(64 * 1024),
        }
    }

    async fn send_bytes(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
        self.stream.flush().await.unwrap();
    }

    async fn send_ch0(&mut self, pkt: &Ch0Packet) {
        let raw = pkt.encode_mux_frame().unwrap();
        self.send_bytes(&raw).await;
    }

    async fn send_ch1(&mut self, env: &Ch1EventEnvelope) {
        let raw = encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, env).unwrap();
        self.send_bytes(&raw).await;
    }

    async fn recv_frame(&mut self) -> MuxFrame {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(frame) = try_decode_mux_frame(&mut self.buf).unwrap() {
                    return frame;
                }
                let mut tmp = [0u8; 8192];
                let n = self.stream.read(&mut tmp).await.unwrap();
                assert!(n > 0, "模拟头显连接提前收到 EOF");
                self.buf.extend_from_slice(&tmp[..n]);
            }
        })
        .await
        .expect("等待头显帧超时")
    }

    async fn recv_next_ch1(&mut self) -> Ch1EventEnvelope {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = self.recv_frame().await;
                if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT {
                    return decode_ch1_event(&frame.payload).unwrap();
                }
            }
        })
        .await
        .expect("等待下一帧 Ch1 事件超时")
    }

    async fn complete_ch0_handshake(&mut self, hmd_service_id: &str, pdc_channel: u32) {
        let req = ConnectPeerServiceRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd_dev_01".to_owned(),
                device_name: "PICO Space Pro".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "6.3.1".to_owned(),
            }),
            service_info: Some(ServiceInfo {
                service_id: hmd_service_id.to_owned(),
                service_name: "PICO".to_owned(),
                service_version: "2.5.6.7".to_owned(),
                service_type: ServiceType::StreamingServiceMrExternal.as_i32(),
            }),
            connection_id: "conn_lEn3BQ".to_owned(),
            session_token: String::new(),
        };
        self.send_ch0(&build_connect_peer_service_request(1, &req))
            .await;

        let mut got_connect_resp = false;
        let mut got_alloc_req = false;
        while !(got_connect_resp && got_alloc_req) {
            let f = self.recv_frame().await;
            if f.channel != CHANNEL_CH0 {
                continue;
            }
            match Ch0Packet::decode(&f.payload).unwrap() {
                Ch0Packet::Response { seq: 1, .. } => got_connect_resp = true,
                Ch0Packet::Request {
                    cmd: CMD_PROCESS_SERVICE_REQUEST,
                    seq,
                    payload,
                } => {
                    let alloc = decode_allocate_switch_channel(&payload).unwrap();
                    assert_eq!(alloc.service_name, SWITCH_NAME_PICO_CONNECT);
                    assert_eq!(alloc.channel_id, 1);
                    self.send_ch0(&build_allocate_switch_channel_response(seq))
                        .await;
                    got_alloc_req = true;
                }
                _ => {}
            }
        }

        self.send_ch0(&build_allocate_switch_channel_request(
            2,
            SWITCH_NAME_PICO_CONNECT,
            1,
        ))
        .await;
        self.send_ch0(&build_allocate_switch_channel_request(
            3,
            SWITCH_NAME_PDC,
            pdc_channel,
        ))
        .await;

        let reset_ev = self.recv_next_ch1().await;
        match reset_ev {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ResetConnectPermission(r)) => {
                assert_eq!(
                    r.reason.unwrap().result_code,
                    RESULT_CODE_INIT_CONNECT_PERMISSION
                );
                assert_eq!(r.state_type, PicoConnectState::Idle.as_i32());
            }
            other => panic!("期望 ResetConnectPermissionEvent, 实际收到: {other:?}"),
        }
    }

    async fn apply_permission(
        &mut self,
        token: &str,
    ) -> pico_protocol::messages::ApplyConnectPermissionResponse {
        self.send_ch1(&Ch1EventEnvelope::PreAuth(
            PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
                device_info: Some(DeviceInfo {
                    device_id: "hmd_dev_01".to_owned(),
                    device_name: "PICO Space Pro".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "6.3.1".to_owned(),
                }),
                connection_type: ConnectionType::Tcp.as_i32(),
                token: token.to_owned(),
            }),
        ))
        .await;
        match self.recv_next_ch1().await {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(resp)) => {
                *resp
            }
            other => panic!("期望 ApplyConnectPermissionResponse, 实际收到: {other:?}"),
        }
    }

    async fn send_connect_request(&mut self) {
        self.send_ch1(&Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(
            Box::new(ConnectToExternalDeviceRequest {
                external_device_info: None,
                connection_type: ConnectionType::Tcp.as_i32(),
                local_address: "127.0.0.1".to_owned(),
                peer_address: "127.0.0.1".to_owned(),
                is_only_km_reverse_control: false,
                hmd_device_info: Some(DeviceInfo {
                    device_id: "hmd_dev_01".to_owned(),
                    device_name: "PICO Space Pro".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "6.3.1".to_owned(),
                }),
                app_info: None,
            }),
        )))
        .await;
    }
}

fn test_runtime_config(tmp: &tempfile::TempDir) -> AgentRuntimeConfig {
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("pico-rs"));
    let mut cfg = AgentRuntimeConfig::production(runtime_paths);
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.advertise_ipv4_override = Some(Ipv4Addr::new(192, 168, 50, 16));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.ch0_keepalive_interval = Duration::from_millis(80);
    cfg.shm_name = format!("pico-e2e-{}", std::process::id());
    cfg
}

async fn connect_gui_client(
    sock_path: &std::path::Path,
    initial_log_level: DiagnosticLogLevel,
) -> (UnixStream, pico_ipc::control::ControlHandshakeAck) {
    let mut stream = UnixStream::connect(sock_path).await.unwrap();
    write_control_frame(
        &mut stream,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level,
        }),
    )
    .await
    .unwrap();
    match read_control_frame::<_, ControlServerMessage>(&mut stream)
        .await
        .unwrap()
    {
        ControlServerMessage::HandshakeAck(ack) => (stream, *ack),
        other => panic!("期望 HandshakeAck, 实际收到: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_headset_manual_probe_ch0_gate_auth_audio_confirm_reject_and_keepalive() {
    let tmp = tempfile::tempdir().unwrap();
    let virtual_mic_writes = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let tray_history = Arc::new(Mutex::new(Vec::<TrayMenuSnapshot>::new()));

    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: true,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg.wireless_confirm_timeout = Duration::from_secs(30);
    cfg.audio_backend = Some(Box::new(MockAudioBackend {
        virtual_mic_writes: Arc::clone(&virtual_mic_writes),
        stop_count: Arc::new(Mutex::new(0)),
    }));
    cfg.tray_backend = Some(Box::new(MockTrayBackend {
        history: Arc::clone(&tray_history),
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();

    // 1. 模拟头显监听反向 TCP 端口，并向 agent 的 manual_probe 端口发送 19 字节探测报文
    let hmd_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hmd_port = hmd_listener.local_addr().unwrap().port();
    let probe = ManualIpProbe::new("hmd_vKFJGVOr", hmd_port).unwrap();
    let mut probe_stream = TcpStream::connect(agent.manual_probe_addr).await.unwrap();
    probe_stream.write_all(&probe.encode()).await.unwrap();
    drop(probe_stream);

    // 2. 接受 agent 反向 TCP 拨号，首帧必须为 17 字节 PRC1 前导帧
    let (hmd_tcp, _) = tokio::time::timeout(Duration::from_secs(3), hmd_listener.accept())
        .await
        .expect("等待 agent 反向 TCP 拨号超时")
        .unwrap();
    let mut hmd = MockHeadsetConn::new(hmd_tcp);
    let first_frame = hmd.recv_frame().await;
    assert_eq!(first_frame.channel, CHANNEL_PREAMBLE);
    let _prc1 = Prc1Preamble::decode_from_mux(&first_frame).unwrap();

    // 3. Ch0 握手完成前发送非 Ch0 且非 PRC1 的帧（ch=1, ch=2, ch=3）必须严格丢弃
    for bad_ch in [1u8, 2u8, 3u8] {
        let bogus = encode_mux_frame_bytes(bad_ch, b"unregistered_payload").unwrap();
        hmd.send_bytes(&bogus).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QuerySecurityStats(tx))
        .await
        .unwrap();
    let sec_stats = rx.await.unwrap();
    assert_eq!(sec_stats.dropped_unregistered_frames, 3);

    // 4. 完成 Ch0 握手（含 PDC 保留 ch=2），随后在未授权态注入 AuthCh1 与上下行音频，必须全部拦截
    hmd.complete_ch0_handshake("hmd_vKFJGVOr", 2).await;

    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
        PchActiveEvent {
            active: true,
            show_cursor: false,
        },
    )))
    .await;
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: r#"{"game":{"asw":true}}"#.to_owned(),
        },
    )))
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QuerySecurityStats(tx))
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap().blocked_unauth_ch1_events, 2);
    assert!(!agent.state_rx.borrow().streaming_settings.game_asw);

    // 未授权态触发下行采集与入站麦克风帧：均被 MediaSessionGate / ChannelTable 拦截，绝不外发或写入虚拟麦克风
    let pcm = vec![0x55u8; AUDIO_PCM_10MS_BYTES];
    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: pcm.clone(),
            reply: tx,
        })
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap(), 0);
    hmd.send_bytes(&encode_mux_frame_bytes(3, &pcm).unwrap())
        .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(virtual_mic_writes.lock().unwrap().is_empty());

    // 5. 连入 GUI 客户端，发起访客权限与无线连接请求 -> 进入 30 秒确认期
    let (mut gui, _ack) =
        connect_gui_client(&agent.runtime_paths.gui_socket(), DiagnosticLogLevel::Warn).await;
    let perm_resp = hmd.apply_permission("1234567890123456").await;
    assert_eq!(perm_resp.result.unwrap().result_code, 0);

    hmd.send_connect_request().await;
    let mut state_rx = agent.state_rx.clone();
    let req_token = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let ConnectionStateView::AwaitingWirelessConfirm(ref p) =
                state_rx.borrow_and_update().connection_state
            {
                return p.request_token;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    // 挂起期间头显重发连接请求 -> 立即收到 0x10000404 且不带 config_json_str
    hmd.send_connect_request().await;
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(dup)) => {
            assert_eq!(
                dup.result.unwrap().result_code,
                RESULT_CODE_INVALID_PEER_CONNECT_STATE
            );
            assert_eq!(dup.state_type, PicoConnectState::Connecting.as_i32());
            assert!(dup.config_json_str.is_empty());
        }
        other => panic!("期望重复连接 0x10000404 响应, 实际收到: {other:?}"),
    }

    // 6. 确认期内主动拒绝 -> 严格发出拒绝双帧 (ConnectResponse(-1, Idle) + UpdateDeviceStateEvent(Idle))
    write_control_frame(
        &mut gui,
        &ControlClientMessage::Request {
            request_id: 101,
            command: ControlCommand::RespondWirelessConfirm {
                request_token: req_token,
                accept: false,
            },
        },
    )
    .await
    .unwrap();

    let reject_1 = hmd.recv_next_ch1().await;
    let reject_2 = hmd.recv_next_ch1().await;
    match reject_1 {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(r)) => {
            assert_eq!(r.result.unwrap().result_code, -1);
            assert_eq!(r.state_type, PicoConnectState::Idle.as_i32());
            assert!(!r.config_json_str.is_empty());
        }
        other => panic!("拒绝首帧应为 ConnectResponse(-1, Idle), 实际: {other:?}"),
    }
    match reject_2 {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(u)) => {
            assert_eq!(u.state_type, PicoConnectState::Idle.as_i32());
            assert!(!u.config_json_string.is_empty());
        }
        other => panic!("拒绝次帧应为 UpdateDeviceStateEvent(Idle), 实际: {other:?}"),
    }

    // 头显取消无线确认路径：只回 UpdateDeviceStateEvent(Idle)
    hmd.send_connect_request().await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches!(
                state_rx.borrow_and_update().connection_state,
                ConnectionStateView::AwaitingWirelessConfirm(_)
            ) {
                break;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    hmd.send_ch1(&Ch1EventEnvelope::PreAuth(
        PreAuthCh1Event::CancelWifiConnectConfirm(CancelWifiConnectConfirmRequest {
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
        }),
    ))
    .await;
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(u)) => {
            assert_eq!(u.state_type, PicoConnectState::Idle.as_i32());
        }
        other => panic!("取消无线确认应回 UpdateDeviceStateEvent(Idle), 实际: {other:?}"),
    }

    // 7. 再次发起无线连接并同意 -> 进入 Authorized，双向 48kHz 音频放行
    hmd.send_connect_request().await;
    let req_token_2 = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let ConnectionStateView::AwaitingWirelessConfirm(ref p) =
                state_rx.borrow_and_update().connection_state
            {
                return p.request_token;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    write_control_frame(
        &mut gui,
        &ControlClientMessage::Request {
            request_id: 102,
            command: ControlCommand::RespondWirelessConfirm {
                request_token: req_token_2,
                accept: true,
            },
        },
    )
    .await
    .unwrap();

    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(ok)) => {
            assert_eq!(ok.result.unwrap().result_code, 0);
            assert_eq!(ok.state_type, PicoConnectState::Connected.as_i32());
        }
        other => panic!("期望同意 ConnectResponse, 实际: {other:?}"),
    }
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(ev)) => {
            let caps = &agent.state_rx.borrow().host_capabilities.video_and_memory;
            let expected_code = if !caps.supported_codecs.is_empty() {
                0
            } else {
                -1
            };
            assert_eq!(ev.result.unwrap().result_code, expected_code);
        }
        other => panic!("期望 UpdateGameEnvStateEvent, 实际: {other:?}"),
    }

    let active_gen = agent.media_gate.current_authorized_gen();
    assert_ne!(active_gen, 0);

    // 授权后尚未协商起流前，下行采集仍保持门控静默（0 帧下发）
    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: pcm.clone(),
            reply: tx,
        })
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap(), 0);

    // 校验真实 ksni::Tray 菜单在 Authorized 态展示 IPv4:port 且断开按钮 enabled=true
    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QueryTraySnapshot(tx))
        .await
        .unwrap();
    let tray_auth = rx.await.unwrap();
    assert!(tray_auth.endpoint_label.contains("192.168.50.16:"));
    let ksni_auth = PicoAgentKsniTray::new(tray_auth.clone(), None);
    assert!(ksni_menu_disconnect_enabled(&ksni_auth));

    // 8. 头显发起应用层断开 -> 退回 Ch1Idle（媒体门禁清零、ksni 托盘断开按钮置灰，但底层 TCP 空闲保活不断开）
    hmd.send_ch1(&Ch1EventEnvelope::PreAuth(
        PreAuthCh1Event::DisconnectRequest(Box::new(DisconnectFromPeerDeviceRequest {
            hmd_device_info: None,
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            reason: None,
        })),
    ))
    .await;
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectResponse(resp)) => {
            assert_eq!(resp.result.unwrap().result_code, 0);
        }
        other => panic!("期望 DisconnectResponse, 实际: {other:?}"),
    }

    assert_eq!(agent.media_gate.current_authorized_gen(), 0);
    assert_eq!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::Ch1Idle
    );
    assert!(!agent.state_rx.borrow().disconnect_enabled);

    // 核查真实 ksni::Tray 菜单在「应用层已断开、底层 TCP 空闲保活期」置灰断开按钮 (enabled: false)
    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QueryTraySnapshot(tx))
        .await
        .unwrap();
    let tray_idle = rx.await.unwrap();
    let ksni_idle = PicoAgentKsniTray::new(tray_idle.clone(), None);
    assert!(!tray_idle.disconnect_enabled);
    assert!(
        !ksni_menu_disconnect_enabled(&ksni_idle),
        "应用层断开后的 TCP 空闲保活期，ksni 菜单的断开按钮必须置灰 (enabled: false)"
    );

    // 验证底层 TCP 在应用层断开后仍持续收发 Ch0 KeepAlive 与四时间戳 NTP ClockSync
    let ro_fd = agent.shm_writer.export_readonly_fd().unwrap();
    let shm_reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();
    let mut saw_keepalive = false;
    let mut saw_clock_sync = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !(saw_keepalive && saw_clock_sync) {
            let f = hmd.recv_frame().await;
            if f.channel != CHANNEL_CH0 {
                continue;
            }
            if let Ok(Ch0Packet::Request { cmd, seq, payload }) = Ch0Packet::decode(&f.payload) {
                if cmd == CMD_KEEP_ALIVE {
                    let req = KeepAliveMessage::decode(payload.as_ref()).unwrap();
                    hmd.send_ch0(&build_keep_alive_response(seq, &req)).await;
                    saw_keepalive = true;
                } else if cmd == CMD_CLOCK_SYNC {
                    let req = ClockSyncRequest::decode(payload.as_ref()).unwrap();
                    let t2 = MonotonicNs::now_non_negative_us().saturating_add(5_000);
                    let t3 = t2.saturating_add(50);
                    hmd.send_ch0(&build_clock_sync_response(
                        seq,
                        &pico_protocol::messages::ClockSyncResponse {
                            seq: req.seq,
                            client_send_us: req.client_send_us,
                            server_recv_us: t2,
                            server_send_us: t3,
                        },
                    ))
                    .await;
                    saw_clock_sync = true;
                }
            }
        }
    })
    .await
    .expect("应用层断开后底层 TCP 应持续 Ch0 保活与 NTP ClockSync");

    tokio::time::sleep(Duration::from_millis(60)).await;
    let link_snap = shm_reader.read_link_telemetry();
    assert_eq!(link_snap.session_gen, 0);
    assert!(link_snap.ntp_offset_ns != 0);
    assert!(link_snap.display_period_ns > 0);

    // 核查无 D-Bus 托盘宿主时 KsniTrayBackend 降级构造不报错退出
    let degraded = KsniTrayBackend::degraded(tray_idle);
    assert!(!degraded.is_host_registered());

    agent.shutdown().await;
}

fn ksni_menu_disconnect_enabled(tray: &PicoAgentKsniTray) -> bool {
    for item in tray.menu() {
        if let MenuItem::Standard(std_item) = item
            && (std_item.label == "断开连接" || std_item.label == "拒绝无线连接")
        {
            return std_item.enabled;
        }
    }
    panic!("ksni 菜单中未找到断开连接菜单项");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_launch_single_gui_on_wireless_confirm_delivers_remaining_countdown_and_zero_zombies()
{
    let tmp = tempfile::tempdir().unwrap();
    let pid_file = tmp.path().join("mock_gui.pid");
    let script_path = tmp.path().join("mock_gui.sh");
    let script = format!(
        "#!/bin/sh\necho $$ > {}\nsleep 0.35\nexit 0\n",
        pid_file.display()
    );
    std::fs::write(&script_path, script).unwrap();
    std::fs::set_permissions(&script_path, PermissionsExt::from_mode(0o755)).unwrap();

    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: true,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg.wireless_confirm_timeout = Duration::from_secs(30);
    cfg.gui_launch_spec = GuiLaunchSpec {
        program: script_path,
        args: Vec::new(),
        env: Vec::new(),
    };

    let agent = start_agent_runtime(cfg).await.unwrap();

    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_autolaunch", 2).await;
    let _ = hmd.apply_permission("9999999999999999").await;
    hmd.send_connect_request().await;

    let mut state_rx = agent.state_rx.clone();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches!(
                state_rx.borrow_and_update().connection_state,
                ConnectionStateView::AwaitingWirelessConfirm(_)
            ) {
                break;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    // 期间再次点击托盘「打开控制面板」绝不重复拉起第二实例
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerTrayAction(
            pico_agent::tray::TrayAction::OpenGui,
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(180)).await;

    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QueryGuiSupervisorStats(tx))
        .await
        .unwrap();
    let (launch_count, _reaped, running) = rx.await.unwrap();
    assert_eq!(launch_count, 1, "同一时刻只允许单实例拉起 GUI");
    assert!(running);

    // 模拟 GUI 在倒计时中途连入 gui.sock -> 首包 HandshakeAck 准确下发当前剩余倒计时
    let (_gui_stream, ack) =
        connect_gui_client(&agent.runtime_paths.gui_socket(), DiagnosticLogLevel::Warn).await;
    match ack.initial_state.connection_state {
        ConnectionStateView::AwaitingWirelessConfirm(pending) => {
            assert!(
                pending.remaining_ms > 20_000 && pending.remaining_ms < 29_950,
                "HandshakeAck 应携带准确的实时剩余倒计时，实际 {}ms",
                pending.remaining_ms
            );
            assert_eq!(pending.hmd_name, "PICO Space Pro");
        }
        other => panic!("期望 HandshakeAck 内嵌 AwaitingWirelessConfirm, 实际: {other:?}"),
    }

    let child_pid: i32 = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (tx, rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryGuiSupervisorStats(tx))
                .await
                .unwrap();
            let (launched, reaped, still_running) = rx.await.unwrap();
            if launched == 1 && reaped == 1 && !still_running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("GuiSupervisor 应异步回收已退出的 GUI 子进程");

    let proc_stat = format!("/proc/{child_pid}/stat");
    if let Ok(stat_text) = std::fs::read_to_string(&proc_stat) {
        assert!(
            !stat_text.contains(") Z "),
            "检测到未回收僵尸进程: {stat_text}"
        );
    }

    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preemption_cleans_virtual_displays_shm_timers_and_19_group_config_sync_isolates_host_policy()
 {
    let tmp = tempfile::tempdir().unwrap();
    let vdisp_tracker = Arc::new(MockVirtualDisplayTracker::default());
    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::SameAccount,
        account_user_id: Some("owner_uid_2026".to_owned()),
        confirm_wireless_connect: true,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    let fake_pico_so = tmp.path().join("libopenxr_pico.so");
    std::fs::write(&fake_pico_so, b"ELF").unwrap();
    cfg.openxr_switcher = Some(pico_agent::openxr_runtime::OpenXrRuntimeSwitcher::new(
        tmp.path().join("openxr/1/active_runtime.json"),
        tmp.path().join("pico-rs/openxr_pico_manifest.json"),
        fake_pico_so,
    ));
    cfg.virtual_display_cleanup =
        Some(Arc::clone(&vdisp_tracker) as Arc<dyn VirtualDisplayCleanup>);
    cfg.virtual_display_provider = Some(Arc::new(
        in_memory_vdisp::InMemoryVirtualOutputProvider::new(),
    ));
    let pch_sink: Arc<
        std::sync::Mutex<Option<Arc<dyn pico_agent::host_input_capture::HostInputEventSink>>>,
    > = Arc::new(std::sync::Mutex::new(None));
    struct InMemoryEchoHostCapture {
        sink_slot: Arc<
            std::sync::Mutex<Option<Arc<dyn pico_agent::host_input_capture::HostInputEventSink>>>,
        >,
        kbd_forward: bool,
    }
    impl pico_agent::host_input_capture::CustomHostCaptureBackend for InMemoryEchoHostCapture {
        fn on_attach_sink(
            &mut self,
            sink: Arc<dyn pico_agent::host_input_capture::HostInputEventSink>,
        ) {
            *self.sink_slot.lock().unwrap() = Some(sink);
        }
        fn on_enter_pch(
            &mut self,
            keyboard_forward: bool,
            _sink: &dyn pico_agent::host_input_capture::HostInputEventSink,
        ) {
            self.kbd_forward = keyboard_forward;
        }
        fn on_set_keyboard_forward(
            &mut self,
            forward: bool,
            sink: &dyn pico_agent::host_input_capture::HostInputEventSink,
        ) {
            let was_on = self.kbd_forward;
            self.kbd_forward = forward;
            if was_on && !forward {
                sink.emit(
                    pico_agent::host_input_capture::HostInputCaptureEvent::KeyboardForwardStopped {
                        released_keys: Vec::new(),
                    },
                );
            }
        }
        fn on_exit_pch(
            &mut self,
            remote_initiated: bool,
            reason: pico_agent::host_input_capture::HostCaptureDeactivateReason,
            sink: &dyn pico_agent::host_input_capture::HostInputEventSink,
        ) {
            self.kbd_forward = false;
            sink.emit(
                pico_agent::host_input_capture::HostInputCaptureEvent::Deactivated {
                    reason,
                    released_buttons: Vec::new(),
                    released_keys: Vec::new(),
                    emit_keyboard_reset: false,
                    emit_pch_inactive: !remote_initiated,
                },
            );
        }
    }
    cfg.host_input_capture_backend = Some(Box::new(InMemoryEchoHostCapture {
        sink_slot: Arc::clone(&pch_sink),
        kbd_forward: false,
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();
    let ro_fd = agent.shm_writer.export_readonly_fd().unwrap();
    let shm_reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();

    // 1. 同账号校验：错误 Token 拒绝，正确 Token 免无线确认直连进入 Authorized
    let tcp_1 = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd_1 = MockHeadsetConn::new(tcp_1);
    hmd_1.complete_ch0_handshake("hmd_same_acc_1", 2).await;

    let bad_perm = hmd_1.apply_permission("wrong_uid").await;
    assert_ne!(bad_perm.result.unwrap().result_code, 0);

    let ok_perm = hmd_1.apply_permission("owner_uid_2026").await;
    assert_eq!(ok_perm.result.unwrap().result_code, 0);
    hmd_1.send_connect_request().await;
    let _ = hmd_1.recv_next_ch1().await;
    let _ = hmd_1.recv_next_ch1().await;

    let g1 = agent.media_gate.current_authorized_gen();
    assert_ne!(g1, 0);
    agent.shm_writer.publish_pose(
        g1,
        &PoseFrameData {
            sample_time: MonotonicNs::from_raw_ns(777_000),
            ..PoseFrameData::default()
        },
    );
    assert!(shm_reader.read_latest_pose().is_some());

    // 2. 虚拟屏创建 -> 切分辨率 -> PCH 非对称回显 -> kbd_forward 边沿键盘重置
    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "req_add_1".to_owned(),
                frame_rate: 90,
            }),
        ))
        .await;
    let added_id = match hmd_1.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            assert_eq!(r.result.unwrap().result_code, 0);
            r.display_info.unwrap().display_id
        }
        other => panic!("期望 AddVirtualDisplayResponse, 实际: {other:?}"),
    };
    match hmd_1.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(u)) => {
            assert!(u.add_flag);
            assert_eq!(u.display_info.unwrap().display_id, added_id);
        }
        other => panic!("期望 UpdateDisplayEvent(add_flag=true), 实际: {other:?}"),
    }

    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
                request_id: "req_res_1".to_owned(),
                display_id: added_id.clone(),
                resolution: Some(DisplayResolution {
                    width: 3840.0,
                    height: 2160.0,
                    scale: 1.0,
                }),
            }),
        ))
        .await;
    assert!(matches!(
        hmd_1.recv_next_ch1().await,
        Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(_))
    ));
    assert!(matches!(
        hmd_1.recv_next_ch1().await,
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(_))
    ));

    // 方案 B（S09 f#19006 -> f#19008）：头显主动发来 PCHActiveEvent(active=true) 且 evdev 捕获可用时，
    // 立即原样回显 PCHActiveEvent(active=true) 进入态 B；kbd_forward on->off 发 4 字节 keyboard_reset；
    // 收到 PCHActiveEvent(active=false) 时释放捕获且不回显。
    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
            PchActiveEvent {
                active: true,
                show_cursor: false,
            },
        )))
        .await;
    match hmd_1.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(echo)) => assert!(echo.active),
        other => panic!(
            "头显主动发起 PCHActiveEvent(true) 必须立即回显 PCHActiveEvent(true), 实际: {other:?}"
        ),
    }
    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DynamicCommand(
            DynamicCommandEvent {
                command: "kbd_forward_on".to_owned(),
            },
        )))
        .await;
    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DynamicCommand(
            DynamicCommandEvent {
                command: "kbd_forward_off".to_owned(),
            },
        )))
        .await;
    match hmd_1.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)) => {
            assert_eq!(ev, InputDeviceEvent::keyboard_reset());
        }
        other => panic!("期望 kbd_forward on->off 触发 keyboard_reset, 实际: {other:?}"),
    }
    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
            PchActiveEvent {
                active: false,
                show_cursor: false,
            },
        )))
        .await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 3. 19 组 ChangeConfigEvent 双向同步 + PeerConfigPatch 物理不碰 HostConnectPolicy
    let (mut gui, _) =
        connect_gui_client(&agent.runtime_paths.gui_socket(), DiagnosticLogLevel::Warn).await;
    let updated_settings = StreamingSettings {
        desktop_sharpen_pct: 99,
        desktop_mipmap_bias: -0.05,
        desktop_clipboard: true,
        game_performance_panel: true,
        game_asw: true,
        game_sharpen_pct: 41,
        game_super_resolution: true,
        game_gamma_ui: 1.16,
        game_color_mode: ColorMode::Rec2020,
        developer_mode: false,
        alpha_enabled: true,
        depth_enabled: true,
        vst_chroma_key: Some(VstChromaKey {
            enabled: true,
            algorithm: 3,
            key_color: [0.0, 1.0, 0.0],
            similarity: 0.4,
            smoothness: 0.1,
            spill: 0.2,
            saturation_guard: 0.3,
            sv_weight: 0.5,
            transparency: 0.9,
            history_colors: vec![ChromaHistoryColor {
                key_color: [0.0, 1.0, 0.0],
                transparency: 1.0,
            }],
        }),
        game_hand_tracking: true,
        game_controller_sensitivity_pct: 74,
        game_face_tracking: FaceTrackingPreset::VrcftCompat,
        game_auto_bitrate: false,
        audio_desktop_spatial_enabled: false,
        audio_mic_enabled: false,
        audio_output: AudioOutputMode::Hmd,
        ..StreamingSettings::default()
    };

    write_control_frame(
        &mut gui,
        &ControlClientMessage::Request {
            request_id: 201,
            command: ControlCommand::UpdateStreamingSettings(updated_settings.clone()),
        },
    )
    .await
    .unwrap();

    let all_patches = StreamingSettings::default().diff_patches(&updated_settings);
    assert_eq!(all_patches.len(), 19);
    let mut received_wire_keys = Vec::new();
    for _ in 0..all_patches.len() {
        match hmd_1.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(c)) => {
                received_wire_keys.push(c.config_json_string);
            }
            other => panic!("期望 ChangeConfigEvent, 实际: {other:?}"),
        }
    }
    let joined = received_wire_keys.join("\n");
    assert!(joined.contains("\"sharpenRate\":0.95"));
    assert!(joined.contains("\"gamma\":1.044"));
    assert!(joined.contains("\"controllerSensitivity\":37"));
    assert!(joined.contains("\"faceTrackingTransferProtocol\":2"));
    assert!(!joined.contains("\"runtime\":"));
    assert!(!joined.contains("edgeSmoothing"));

    write_control_frame(
        &mut gui,
        &ControlClientMessage::Request {
            request_id: 2015,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: true,
            },
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if agent.state_rx.borrow().openxr_runtime.is_pico_active {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("SetSystemOpenXrRuntime(true) 应激活本机 PICO OpenXR");
    assert_eq!(
        agent.state_rx.borrow().openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::OpenXr)
    );

    // HMD 回发包含恶意 connect.* 注入的 ChangeConfigEvent -> HostConnectPolicy 绝不被改动
    let malicious = r#"{
        "connect": {
            "verification": false,
            "token": "attacker",
            "confirmWirelessConnect": false,
            "autoConnect": true,
            "autoKmReverseControl": true
        },
        "game": { "asw": false, "performancePanel": false }
    }"#;
    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
            ChangeConfigEvent {
                config_json_string: malicious.to_owned(),
            },
        )))
        .await;

    tokio::time::sleep(Duration::from_millis(80)).await;
    let snap = agent.state_rx.borrow().clone();
    assert!(!snap.streaming_settings.game_asw);
    assert!(snap.connect_policy.confirm_wireless_connect);
    assert!(!snap.connect_policy.auto_connect);
    assert!(!snap.connect_policy.auto_km_reverse_control);

    let reloaded = HostConfigStore::load_or_default(tmp.path().join("agent_config.json")).unwrap();
    assert!(!reloaded.streaming.developer_mode);
    assert!(reloaded.streaming.alpha_enabled);
    assert_eq!(
        reloaded.openxr_preferred_runtime(),
        Some(OpenXrRuntimeChoice::OpenXr)
    );
    assert_eq!(
        reloaded.connect_policy.account_user_id.as_deref(),
        Some("owner_uid_2026")
    );
    let wireless_json: serde_json::Value = serde_json::from_str(
        &encode_full_wire_config_for_mode(
            &reloaded.streaming,
            &reloaded.connect_policy,
            &[],
            false,
        )
        .unwrap(),
    )
    .unwrap();
    let dpvr_json: serde_json::Value = serde_json::from_str(
        &encode_full_wire_config_for_mode(&reloaded.streaming, &reloaded.connect_policy, &[], true)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(wireless_json["game"]["gamma"], 1.044);
    assert_eq!(dpvr_json["game"]["gamma"], 1.16);
    assert_eq!(wireless_json["game"]["alpha_extension"], false);

    // 4. 通过 GUI `ControlCommand::ConnectManualPeer` 主动反连新头显端点并抢占旧连接 -> 清理虚拟屏与 SHM
    let hmd2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hmd2_port = hmd2_listener.local_addr().unwrap().port();
    write_control_frame(
        &mut gui,
        &ControlClientMessage::Request {
            request_id: 202,
            command: ControlCommand::ConnectManualPeer {
                peer_ip: "127.0.0.1".to_owned(),
                peer_port: Some(hmd2_port),
            },
        },
    )
    .await
    .unwrap();

    let (tcp_2, _) = tokio::time::timeout(Duration::from_secs(3), hmd2_listener.accept())
        .await
        .expect("ConnectManualPeer 应主动反向拨号目标端点")
        .unwrap();
    let mut hmd_2 = MockHeadsetConn::new(tcp_2);
    let prc1_first = hmd_2.recv_frame().await;
    assert_eq!(prc1_first.channel, CHANNEL_PREAMBLE);
    let _ = Prc1Preamble::decode_from_mux(&prc1_first).unwrap();

    // 同步发送头显侧 17 字节 PRC1 帧确认识别计数
    let peer_prc1 = Prc1Preamble::new([0xAA, 0xBB, 0xCC, 0xDD, 1, 2, 3, 4]).encode_frame();
    hmd_2.send_bytes(&peer_prc1).await;

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if agent.media_gate.current_authorized_gen() == 0
                && !vdisp_tracker.torndown.lock().unwrap().is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("新连接抢占应自动清理旧虚拟屏与媒体门禁");

    assert!(vdisp_tracker.torndown.lock().unwrap().contains(&added_id));
    assert!(shm_reader.read_latest_pose().is_none());

    // 关闭旧连接 hmd_1 不应误杀新连接 hmd_2
    drop(hmd_1);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::HandshakingCh0
    );

    hmd_2.complete_ch0_handshake("hmd_preempt_2", 2).await;
    let _ = hmd_2.apply_permission("owner_uid_2026").await;
    hmd_2.send_connect_request().await;
    let _ = hmd_2.recv_next_ch1().await;
    let _ = hmd_2.recv_next_ch1().await;
    hmd_2
        .send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "r2".to_owned(),
                frame_rate: 90,
            }),
        ))
        .await;
    let v2_id = match hmd_2.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            r.display_info.unwrap().display_id
        }
        other => panic!("unexpected: {other:?}"),
    };
    let _ = hmd_2.recv_next_ch1().await;
    hmd_2
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(
            CloseDisplayRequest {
                request_id: "c2".to_owned(),
                display_id: vec![v2_id.clone()],
            },
        )))
        .await;
    assert!(matches!(
        hmd_2.recv_next_ch1().await,
        Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayResponse(_))
    ));
    match hmd_2.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(u)) => {
            assert!(!u.add_flag);
            assert_eq!(u.display_info.unwrap().display_id, v2_id);
        }
        other => panic!("关闭虚拟屏后必须补发 UpdateDisplayEvent(add_flag=false), 实际: {other:?}"),
    }

    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QuerySecurityStats(tx))
        .await
        .unwrap();
    let stats = rx.await.unwrap();
    assert!(stats.prc1_reconnects >= 1);
    assert!(stats.ignored_peer_connect_fields >= 5);

    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wireless_confirm_timeout_emits_dual_reject_frames_and_preemption_cancels_timer() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: true,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg.wireless_confirm_timeout = Duration::from_millis(220);

    let agent = start_agent_runtime(cfg).await.unwrap();

    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_timeout", 2).await;
    let _ = hmd.apply_permission("0000").await;
    hmd.send_connect_request().await;

    let f1 = hmd.recv_next_ch1().await;
    let f2 = hmd.recv_next_ch1().await;
    assert!(matches!(
        f1,
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(ref r))
            if r.result.as_ref().unwrap().result_code == -1
    ));
    assert!(matches!(
        f2,
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(u)) if u.state_type == PicoConnectState::Idle.as_i32()
    ));
    assert_eq!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::Ch1Idle
    );

    hmd.send_connect_request().await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(matches!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::AwaitingWirelessConfirm(_)
    ));

    // L1：等待无线确认弹窗期间，另一台陌生头显连入只能拿到 state_type = Connecting，绝不打断原确认弹窗
    {
        let tcp_stranger = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
        let mut stranger = MockHeadsetConn::new(tcp_stranger);
        stranger.complete_ch0_handshake("hmd_stranger_conn", 2).await;
        stranger
            .send_ch1(&Ch1EventEnvelope::PreAuth(
                PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
                    device_info: Some(DeviceInfo {
                        device_id: "hmd_stranger_dev_99".to_owned(),
                        device_name: "Stranger HMD".to_owned(),
                        device_os_type: "Android".to_owned(),
                        device_version: "6.3.1".to_owned(),
                    }),
                    connection_type: ConnectionType::Tcp.as_i32(),
                    token: "0000".to_owned(),
                }),
            ))
            .await;
        match stranger.recv_next_ch1().await {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(resp)) => {
                assert_eq!(resp.result.unwrap().result_code, 0);
                assert_eq!(
                    resp.state_type,
                    PicoConnectState::Connecting.as_i32(),
                    "AwaitingWirelessConfirm 期间陌生头显必须收到 Connecting 状态"
                );
            }
            other => panic!("期望 ApplyConnectPermissionResponse(Connecting)，实际: {other:?}"),
        }
        assert!(
            matches!(
                agent.state_rx.borrow().connection_state,
                ConnectionStateView::AwaitingWirelessConfirm(_)
            ),
            "陌生头显查询不得打断当前 AwaitingWirelessConfirm 弹窗"
        );
    }

    // 同一台头显（hmd_timeout）通过 Ch1 鉴权重连，才合法接管并取消挂起的 220ms 确认定时器
    let tcp2 = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd2 = MockHeadsetConn::new(tcp2);
    hmd2.complete_ch0_handshake("hmd_timeout", 2).await;
    let perm2 = hmd2.apply_permission("0000").await;
    assert_eq!(perm2.result.unwrap().result_code, 0);
    assert_eq!(perm2.state_type, PicoConnectState::Idle.as_i32());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::Ch1Idle
    );

    agent.shutdown().await;
}

#[test]
fn dynamic_channel_table_never_conflicts_with_pdc_on_arbitrary_channel() {
    use pico_agent::channel_table::{ChannelTable, MediaChannelRole};

    for pdc_ch in [2u8, 3u8, 4u8, 7u8] {
        let mut table = ChannelTable::new_tcp_initial();
        assert!(ChannelTable::is_reserved_service_name("PDC"));
        table
            .register_named_switch_channel(SWITCH_NAME_PICO_CONNECT, 1)
            .unwrap();
        table
            .register_named_switch_channel(SWITCH_NAME_PDC, pdc_ch)
            .unwrap();

        let mic_ch = table
            .allocate_authorized_media_channel(MediaChannelRole::HeadsetMicInbound)
            .unwrap();
        let trk_ch = table
            .allocate_authorized_media_channel(MediaChannelRole::TrackingStream)
            .unwrap();
        assert_ne!(mic_ch, pdc_ch);
        assert_ne!(trk_ch, pdc_ch);
        assert_ne!(mic_ch, trk_ch);
        assert_ne!(mic_ch, 1);
        assert_ne!(trk_ch, 1);
        assert!(
            table
                .bind_authorized_media_channel(pdc_ch, MediaChannelRole::VideoStream)
                .is_err()
        );
    }
}

#[derive(Debug)]
struct SlowAsyncProbeClipboardBackend {
    candidates: Arc<std::sync::Mutex<Vec<pico_protocol::clipboard::RawClipboardCandidate>>>,
    written: Arc<std::sync::Mutex<Vec<pico_protocol::clipboard::NormalizedClipboard>>>,
    io_delay: Duration,
}

impl pico_agent::clipboard::ClipboardBackend for SlowAsyncProbeClipboardBackend {
    fn is_available(&self) -> bool {
        true
    }

    fn read_candidates(
        &self,
    ) -> Result<
        Vec<pico_protocol::clipboard::RawClipboardCandidate>,
        pico_agent::clipboard::ClipboardError,
    > {
        if !self.io_delay.is_zero() {
            std::thread::sleep(self.io_delay);
        }
        Ok(self.candidates.lock().unwrap().clone())
    }

    fn write_normalized(
        &self,
        content: &pico_protocol::clipboard::NormalizedClipboard,
    ) -> Result<(), pico_agent::clipboard::ClipboardError> {
        if !self.io_delay.is_zero() {
            std::thread::sleep(self.io_delay);
        }
        self.written.lock().unwrap().push(content.clone());
        let echoed_mime = match content.kind {
            pico_protocol::clipboard::ClipboardMimeKind::ImagePng => "image/png",
            pico_protocol::clipboard::ClipboardMimeKind::ImageJpeg => "image/jpeg",
            pico_protocol::clipboard::ClipboardMimeKind::TextHtml => "text/html",
            pico_protocol::clipboard::ClipboardMimeKind::ApplicationRtf => "text/rtf",
            pico_protocol::clipboard::ClipboardMimeKind::TextPlain => "text/plain;charset=utf-8",
        };
        *self.candidates.lock().unwrap() = vec![pico_protocol::clipboard::RawClipboardCandidate {
            raw_mime: echoed_mime.to_owned(),
            plain_text: content.plain_text.clone(),
            payload_bytes: content.data.clone(),
        }];
        Ok(())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn current_thread_runtime_auto_polls_local_clipboard_and_async_writes_remote_without_loopback()
 {
    let tmp = tempfile::tempdir().unwrap();
    let candidates = Arc::new(std::sync::Mutex::new(Vec::new()));
    let written = Arc::new(std::sync::Mutex::new(Vec::new()));

    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: false,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg.clipboard_poll_interval = Duration::from_millis(40);
    cfg.clipboard_backend = Some(Box::new(SlowAsyncProbeClipboardBackend {
        candidates: Arc::clone(&candidates),
        written: Arc::clone(&written),
        io_delay: Duration::from_millis(50),
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();

    // 1) 建立连接并直接进入 Authorized（Guest + confirm_wireless_connect=false）
    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_clip_auto", 2).await;
    let _ = hmd.apply_permission("0000").await;
    hmd.send_connect_request().await;
    let _ = hmd.recv_next_ch1().await; // ConnectResponse
    let _ = hmd.recv_next_ch1().await; // UpdateGameEnvState

    // 通过 GUI 控制端开启 desktop_clipboard = true
    let (mut gui_stream, _) =
        connect_gui_client(&agent.runtime_paths.gui_socket(), DiagnosticLogLevel::Warn).await;
    let mut settings = agent.state_rx.borrow().streaming_settings.clone();
    settings.desktop_clipboard = true;
    write_control_frame(
        &mut gui_stream,
        &ControlClientMessage::Request {
            request_id: 901,
            command: ControlCommand::UpdateStreamingSettings(settings),
        },
    )
    .await
    .unwrap();
    loop {
        match read_control_frame::<_, ControlServerMessage>(&mut gui_stream)
            .await
            .unwrap()
        {
            ControlServerMessage::Response {
                request_id: 901,
                result,
            } => {
                result.unwrap();
                break;
            }
            _ => continue,
        }
    }

    // 吸收配置增量 ChangeConfigEvent
    let _ = hmd.recv_next_ch1().await;

    // 2) 不发送 RuntimeControlCommand::PollLocalClipboard，直接修改宿主机剪贴板内容，
    //    验证单线程事件循环定时器自动后台采样并在不阻塞控制命令的前提下向头显发出 ClipboardUpdateEvent
    *candidates.lock().unwrap() = vec![pico_protocol::clipboard::RawClipboardCandidate {
        raw_mime: "text/plain;charset=utf-8".to_owned(),
        plain_text: "host-copied-auto-sync".to_owned(),
        payload_bytes: Vec::new(),
    }];

    // 同时发一次控制命令验证单线程主循环未被 50ms 阻塞剪贴板读管道卡死
    let (rev_tx, rev_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::PublishSnapshotNow(rev_tx))
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_millis(500), rev_rx)
        .await
        .expect("主事件循环不应被剪贴板阻塞 I/O 卡住")
        .unwrap();

    let emitted = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match hmd.recv_next_ch1().await {
                Ch1EventEnvelope::Auth(AuthCh1Event::ClipboardUpdate(ev)) => return ev,
                _ => continue,
            }
        }
    })
    .await
    .expect("生产事件循环必须通过周期定时器自动异步采样并向头显发出 ClipboardUpdateEvent");
    assert_eq!(emitted.mime_type, "text/plain");
    assert_eq!(emitted.text, "host-copied-auto-sync");

    // 3) 模拟头显发回一条新的远端 ClipboardUpdateEvent，验证异步写入宿主机剪贴板成功
    let remote_ev = pico_protocol::clipboard::NormalizedClipboard::normalize(
        "text/html",
        "from-headset",
        b"<b>from-headset</b>",
    )
    .unwrap()
    .to_wire_event()
    .unwrap();
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ClipboardUpdate(
        remote_ev,
    )))
    .await;

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if written.lock().unwrap().len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("远端 ClipboardUpdateEvent 必须通过后台线程异步写入宿主机剪贴板");
    assert_eq!(written.lock().unwrap()[0].plain_text, "from-headset");
    assert_eq!(written.lock().unwrap()[0].data, b"<b>from-headset</b>");

    // 4) 等待多个自动轮询周期，验证防回环生效绝不会向头显反向回发 ClipboardUpdateEvent
    let loopback = tokio::time::timeout(Duration::from_millis(350), async {
        loop {
            match hmd.recv_next_ch1().await {
                Ch1EventEnvelope::Auth(AuthCh1Event::ClipboardUpdate(ev)) => return ev,
                _ => continue,
            }
        }
    })
    .await;
    assert!(
        loopback.is_err(),
        "远端写入产生的本地回声必须被严格抑制，绝不能反向回发头显，实际收到: {loopback:?}"
    );

    agent.shutdown().await;
}

// =============================================================================
// 5. 修复 1：Ch0 ClockSync 单调时钟域、相对首包基线漂移、断链重置与无位姿 0.0 Hz
// =============================================================================

#[test]
fn clock_sync_tracker_computes_monotonic_drift_and_resets_baseline_on_clear() {
    let mut tracker = pico_agent::protocol_session::ClockSyncTracker::new();
    assert!(!tracker.is_synced());
    assert_eq!(tracker.baseline_offset_ns(), None);
    assert_eq!(tracker.clock_drift_ns(), 0);

    // 模拟宿主机开机 100s（t1=100_000_000 us），头显开机 600s（领先 +500s），往返延迟 4ms
    let host_t1_1 = 100_000_000_u64;
    let hmd_t2_1 = 600_002_000_u64;
    let hmd_t3_1 = 600_002_100_u64;
    let host_t4_1 = 100_004_100_u64;
    tracker.record_outbound_with_seq_and_t1(1, host_t1_1);
    let m1 = tracker
        .complete_inbound_at_t4(1, host_t1_1, hmd_t2_1, hmd_t3_1, host_t4_1)
        .unwrap();
    assert!(tracker.is_synced());
    assert_eq!(m1.ntp_offset_ns, 500_000_000_000);
    assert_eq!(tracker.baseline_offset_ns(), Some(500_000_000_000));
    assert_eq!(m1.clock_drift_ns, 0);
    assert_eq!(tracker.clock_drift_ns(), 0);

    // 同一次连接第 2 包：头显单调时钟相对基线漂移 +1.25ms（+1_250 us）
    // EWMA 平滑更新（alpha=0.125）吸收单包抖动，仅步进 +156_250 ns；残余偏移为 +1_093_750 ns
    let host_t1_2 = 101_000_000_u64;
    let hmd_t2_2 = 601_003_250_u64;
    let hmd_t3_2 = 601_003_350_u64;
    let host_t4_2 = 101_004_100_u64;
    tracker.record_outbound_with_seq_and_t1(2, host_t1_2);
    let m2 = tracker
        .complete_inbound_at_t4(2, host_t1_2, hmd_t2_2, hmd_t3_2, host_t4_2)
        .unwrap();
    assert_eq!(m2.ntp_offset_ns, 500_001_250_000);
    assert_eq!(m2.clock_drift_ns, 156_250);
    assert_eq!(tracker.clock_drift_ns(), 156_250);
    assert_eq!(m2.residual_offset_ns, 1_093_750);

    // 连续多轮稳定保持 +1.25ms 漂移 -> EWMA 平滑收敛至 +1.25ms，残余偏移回到亚毫秒级
    for i in 3u32..=32 {
        let t1_i = 100_000_000_u64 + u64::from(i) * 1_000_000;
        let t2_i = t1_i + 500_003_250;
        let t3_i = t2_i + 100;
        let t4_i = t1_i + 4_100;
        tracker.record_outbound_with_seq_and_t1(i, t1_i);
        let _ = tracker
            .complete_inbound_at_t4(i, t1_i, t2_i, t3_i, t4_i)
            .unwrap();
    }
    assert!(
        (tracker.clock_drift_ns() - 1_250_000).abs() < 50_000,
        "持续稳定漂移后 clock_drift_ns 必须平滑收敛至 +1.25ms，实际 {}",
        tracker.clock_drift_ns()
    );
    assert!(
        tracker.residual_offset_ns().abs() < 50_000,
        "收敛后残余偏移必须趋近 0，实际 {}",
        tracker.residual_offset_ns()
    );

    // 重连或会话断开：基线与漂移重置为未同步，下一次同步重新建立新基线
    tracker.clear();
    assert!(!tracker.is_synced());
    assert_eq!(tracker.baseline_offset_ns(), None);
    assert_eq!(tracker.clock_drift_ns(), 0);

    tracker.record_outbound_with_seq_and_t1(3, 200_000_000);
    let m3 = tracker
        .complete_inbound_at_t4(3, 200_000_000, 210_002_000, 210_002_100, 200_004_100)
        .unwrap();
    assert!(tracker.is_synced());
    assert_eq!(m3.ntp_offset_ns, 10_000_000_000);
    assert_eq!(m3.clock_drift_ns, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clock_sync_monotonic_e2e_and_zero_hz_without_fresh_poses() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        confirm_wireless_connect: false,
        ..HostConnectPolicy::default()
    });
    cfg.ch0_keepalive_interval = Duration::from_millis(20);
    cfg.clock_sync_steady_interval = Duration::from_millis(20);

    let agent = start_agent_runtime(cfg).await.unwrap();
    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_test0001", 2).await;

    // 1) 头显主动向 pico-agent 发 Ch0 ClockSyncRequest，验证返回的 t2/t3 处于本机单调时钟微秒域（而非 1970 墙钟）
    let before_us = MonotonicNs::now_non_negative_us();
    hmd.send_ch0(&build_clock_sync_request(
        77,
        &ClockSyncRequest {
            seq: 77,
            client_send_us: before_us,
        },
    ))
    .await;
    let cs_resp = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let f = hmd.recv_frame().await;
            if f.channel != CHANNEL_CH0 {
                continue;
            }
            if let Ok(Ch0Packet::Response {
                seq: 77,
                error_code: 0,
                payload,
            }) = Ch0Packet::decode(&f.payload)
            {
                return pico_protocol::messages::ClockSyncResponse::decode(payload.as_ref())
                    .unwrap();
            }
        }
    })
    .await
    .expect("应收到 Ch0 ClockSyncResponse");
    let after_us = MonotonicNs::now_non_negative_us();
    assert!(
        cs_resp.server_recv_us >= before_us
            && cs_resp.server_recv_us <= after_us.saturating_add(50_000),
        "t2 必须在 CLOCK_MONOTONIC 微秒域内：before={before_us}, t2={}, after={after_us}",
        cs_resp.server_recv_us
    );
    assert!(cs_resp.server_send_us >= cs_resp.server_recv_us);

    // 2) 进入 Authorized 但不发布任何位姿帧 -> tracking_hz 必须为 0.0（绝不能假报 90.0 Hz）
    let perm = hmd.apply_permission("").await;
    assert_eq!(perm.result.unwrap().result_code, 0);
    hmd.send_connect_request().await;
    let _ = hmd.recv_next_ch1().await;
    let _ = hmd.recv_next_ch1().await;

    // 连入 gui.sock 观察 TrackingTelemetry
    let gui_stream = UnixStream::connect(agent.runtime_paths.gui_socket())
        .await
        .unwrap();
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
    let ack: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
    let ControlServerMessage::HandshakeAck(ack) = ack else {
        panic!("期望 HandshakeAck");
    };
    assert_eq!(
        ack.initial_state.tracking_telemetry.tracking_hz, 0.0,
        "无真实位姿帧时即使已授权也必须上报 0.0 Hz"
    );

    // 3) 响应多轮服务端出站 ClockSyncRequest：前 8 轮稳定建立 +30s 基线锚点（跳过早期低 RTT 锚定窗口），
    //    随后 36 轮持续漂移 +2.5ms（滑出 16 样本窗口并完成 EWMA 平滑收敛）
    let mut answered = 0u32;
    tokio::time::timeout(Duration::from_secs(5), async {
        while answered < 44 {
            let f = hmd.recv_frame().await;
            if f.channel != CHANNEL_CH0 {
                continue;
            }
            if let Ok(Ch0Packet::Request { cmd, seq, payload }) = Ch0Packet::decode(&f.payload)
                && cmd == CMD_CLOCK_SYNC
            {
                let req = ClockSyncRequest::decode(payload.as_ref()).unwrap();
                let now_mono_us = MonotonicNs::now_non_negative_us();
                assert!(
                    req.client_send_us.abs_diff(now_mono_us) < 2_000_000,
                    "出站 t1 必须在单调时钟域内，req.t1={}, now_mono_us={now_mono_us}",
                    req.client_send_us
                );
                let extra_drift_us = if answered < 8 { 0 } else { 2_500 };
                let t2 = req
                    .client_send_us
                    .saturating_add(30_000_000)
                    .saturating_add(extra_drift_us);
                let t3 = t2.saturating_add(20);
                hmd.send_ch0(&build_clock_sync_response(
                    seq,
                    &pico_protocol::messages::ClockSyncResponse {
                        seq: req.seq,
                        client_send_us: req.client_send_us,
                        server_recv_us: t2,
                        server_send_us: t3,
                    },
                ))
                .await;
                answered += 1;
            }
        }
    })
    .await
    .expect("应完成多轮出站 ClockSync 同步");

    let mut saw_drift = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !saw_drift {
            let msg: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
            if let ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
                telemetry,
                ..
            }) = msg
            {
                assert_eq!(
                    telemetry.tracking_hz, 0.0,
                    "仍无位姿帧时 tracking_hz 必须为 0.0"
                );
                if telemetry.clock_synced
                    && (telemetry.clock_drift_ns - 2_500_000).abs() < 1_000_000
                    && (telemetry.aligned_offset_ns - 30_002_500_000).abs() < 2_000_000
                    && telemetry.residual_offset_ns.abs() < 1_000_000
                {
                    saw_drift = true;
                }
            }
        }
    })
    .await
    .expect("应收到经 EWMA 收敛后相对首包基线约 +2.5ms 的时钟同步漂移与对齐残余偏移");

    // 4) 写入新鲜位姿帧 -> tracking_hz 恢复 90.0 Hz；写入过期（>1s）位姿帧 -> tracking_hz 回落 0.0 Hz
    let g = agent.media_gate.current_authorized_gen();
    agent.shm_writer.publish_pose(
        g,
        &PoseFrameData {
            sample_time: MonotonicNs::now(),
            ..PoseFrameData::default()
        },
    );
    let (rev_tx, rev_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::PublishSnapshotNow(rev_tx))
        .await
        .unwrap();
    let _ = rev_rx.await.unwrap();
    assert!(
        (agent.state_rx.borrow().tracking_telemetry.tracking_hz - 90.0).abs() < 0.1,
        "收到新鲜位姿帧后应上报 90.0 Hz"
    );

    agent.shm_writer.publish_pose(
        g,
        &PoseFrameData {
            sample_time: MonotonicNs::now().saturating_add_ns(-2_500_000_000),
            ..PoseFrameData::default()
        },
    );
    let (rev_tx2, rev_rx2) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::PublishSnapshotNow(rev_tx2))
        .await
        .unwrap();
    let _ = rev_rx2.await.unwrap();
    assert_eq!(
        agent.state_rx.borrow().tracking_telemetry.tracking_hz,
        0.0,
        "位姿超过 1s 失活窗口后 tracking_hz 必须回落 0.0"
    );

    // 5) 会话断开时重置时钟同步态与漂移
    hmd.send_ch1(&Ch1EventEnvelope::PreAuth(
        PreAuthCh1Event::DisconnectRequest(Box::new(DisconnectFromPeerDeviceRequest {
            hmd_device_info: None,
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            reason: None,
        })),
    ))
    .await;
    let _ = hmd.recv_next_ch1().await;
    let snap = agent.state_rx.borrow().clone();
    assert!(!snap.tracking_telemetry.clock_synced);
    assert_eq!(snap.tracking_telemetry.clock_drift_ns, 0);
    assert_eq!(snap.tracking_telemetry.tracking_hz, 0.0);

    agent.shutdown().await;
}

// =============================================================================
// 6. 修复 2：无活跃推流门控丢弃 streaming_qos_sample；有活跃推流时 ClockSync 不冲零码率
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qos_rx_kbps_gated_by_active_video_stream_and_clock_sync_never_zeroes_bitrate() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        confirm_wireless_connect: false,
        ..HostConnectPolicy::default()
    });
    cfg.ch0_keepalive_interval = Duration::from_millis(80);
    cfg.host_capabilities_override = Some(HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::Hevc],
            vulkan_external_memory_dma_buf: true,
            vulkan_external_memory_opaque_fd: false,
            vulkan_external_semaphore_fd: true,
        },
        ..HostCapabilities::default()
    });
    cfg.virtual_display_provider = Some(Arc::new(
        in_memory_vdisp::InMemoryVirtualOutputProvider::new(),
    ));

    let agent = start_agent_runtime(cfg).await.unwrap();
    let gui_stream = UnixStream::connect(agent.runtime_paths.gui_socket())
        .await
        .unwrap();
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

    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_test0002", 2).await;
    let _ = hmd.apply_permission("").await;
    hmd.send_connect_request().await;
    let _ = hmd.recv_next_ch1().await;
    let _ = hmd.recv_next_ch1().await;

    // 1) 无活跃视频推流时发送 streaming_qos_sample(661_900 kbps) -> 必须被丢弃，不向 GUI 上报非零码率
    let qos_json = r#"{"command":"streaming_qos_sample","final_rx_kbps":661900,"statistic":"instant","window_ms":0,"connection_type":"wifi"}"#;
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DynamicCommand(
        DynamicCommandEvent {
            command: qos_json.to_owned(),
        },
    )))
    .await;

    // 响应一轮 ClockSync，确保 RTT 经 TrackingTelemetry 送达且无非零 LinkTelemetry 泄漏
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let f = hmd.recv_frame().await;
            if f.channel == CHANNEL_CH0
                && let Ok(Ch0Packet::Request { cmd, seq, payload }) = Ch0Packet::decode(&f.payload)
                && cmd == CMD_CLOCK_SYNC
            {
                let req = ClockSyncRequest::decode(payload.as_ref()).unwrap();
                let t2 = MonotonicNs::now_non_negative_us();
                hmd.send_ch0(&build_clock_sync_response(
                    seq,
                    &pico_protocol::messages::ClockSyncResponse {
                        seq: req.seq,
                        client_send_us: req.client_send_us,
                        server_recv_us: t2,
                        server_send_us: t2.saturating_add(10),
                    },
                ))
                .await;
                break;
            }
        }
    })
    .await
    .unwrap();

    let mut saw_synced_tracking = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !saw_synced_tracking {
            let msg: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
            match msg {
                ControlServerMessage::Diagnostic(DiagnosticFrame::LinkTelemetry {
                    rx_kbps,
                    ..
                }) => {
                    assert_eq!(
                        rx_kbps, 0,
                        "无活跃视频推流会话时不得上报 streaming_qos_sample 码率，实际 rx_kbps={rx_kbps}"
                    );
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
                    telemetry,
                    ..
                }) if telemetry.clock_synced => {
                    saw_synced_tracking = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("应经 TrackingTelemetry 收到时钟同步与 RTT");

    // 2) 启动视频显示推流会话（StartDisplayStreamingRequest 成功）-> 此时 streaming_qos_sample 正常上报
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "req-vdisp-stream".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    let disp_id = match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            r.display_info.unwrap().display_id
        }
        other => panic!("期望 AddVirtualDisplayResponse, 实际: {other:?}"),
    };
    let _ = hmd.recv_next_ch1().await; // UpdateDisplay(add=true)

    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(
            pico_protocol::messages::StartDisplayStreamingRequest {
                request_id: "req-start-stream".to_owned(),
                streaming_params: vec![pico_protocol::messages::DisplayStreamingParam {
                    display_id: disp_id.clone(),
                    resolution: Some(DisplayResolution {
                        width: 2560.0,
                        height: 1440.0,
                        scale: 1.0,
                    }),
                    frame_rate: 90,
                    bitrate_kbps: 150_000,
                    reason: None,
                    capture_resolution: None,
                }],
            },
        ),
    ))
    .await;
    // 阶段 2 S09 规范：PC 紧邻连发 SetStreamingSessionParamRequest(桌面态) + StartDisplayStreamingResponse(Success)
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(session_req)) => {
            assert_eq!(session_req.action_type, 1);
            let sp = session_req.session_param.expect("应携带 SessionParam");
            assert_eq!(sp.video_tracks.len(), 1);
            assert_eq!(sp.video_tracks[0].display_or_eye_name, disp_id);
        }
        other => panic!("期望 SetStreamingSessionParamRequest, 实际: {other:?}"),
    }
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(resp)) => {
            assert_eq!(resp.result.unwrap().result_code, 0);
        }
        other => panic!("期望 StartDisplayStreamingResponse(Success), 实际: {other:?}"),
    }

    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DynamicCommand(
        DynamicCommandEvent {
            command: r#"{"command":"streaming_qos_sample","final_rx_kbps":145000}"#.to_owned(),
        },
    )))
    .await;

    let mut saw_active_rx = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !saw_active_rx {
            let msg: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
            if let ControlServerMessage::Diagnostic(DiagnosticFrame::LinkTelemetry {
                rx_kbps: 145_000,
                ..
            }) = msg
            {
                saw_active_rx = true;
            }
        }
    })
    .await
    .expect("活跃推流期间应收到 rx_kbps = 145_000");

    // 3) 活跃推流期间再完成一轮 ClockSyncResponse -> 绝不能向 GUI 推送 rx_kbps = 0 冲零码率
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let f = hmd.recv_frame().await;
            if f.channel == CHANNEL_CH0
                && let Ok(Ch0Packet::Request { cmd, seq, payload }) = Ch0Packet::decode(&f.payload)
                && cmd == CMD_CLOCK_SYNC
            {
                let req = ClockSyncRequest::decode(payload.as_ref()).unwrap();
                let t2 = MonotonicNs::now_non_negative_us();
                hmd.send_ch0(&build_clock_sync_response(
                    seq,
                    &pico_protocol::messages::ClockSyncResponse {
                        seq: req.seq,
                        client_send_us: req.client_send_us,
                        server_recv_us: t2,
                        server_send_us: t2.saturating_add(15),
                    },
                ))
                .await;
                break;
            }
        }
    })
    .await
    .unwrap();

    let mut saw_followup_tracking = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !saw_followup_tracking {
            let msg: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
            match msg {
                ControlServerMessage::Diagnostic(DiagnosticFrame::LinkTelemetry {
                    rx_kbps: 0,
                    ..
                }) => {
                    panic!("活跃推流期间 ClockSyncResponse 绝不能推送 rx_kbps = 0 冲零接收码率");
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
                    telemetry,
                    ..
                }) if telemetry.clock_synced => {
                    saw_followup_tracking = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("活跃推流期间 ClockSyncResponse 应继续通过 TrackingTelemetry 刷新 RTT 且不冲零码率");

    // 4) 关闭活跃推流虚拟屏后，码率应归零回退为无活跃流状态
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(
        CloseDisplayRequest {
            request_id: "req-close-stream".to_owned(),
            display_id: vec![disp_id],
        },
    )))
    .await;
    let _ = hmd.recv_next_ch1().await;
    let _ = hmd.recv_next_ch1().await;

    let mut saw_zero_after_close = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !saw_zero_after_close {
            let msg: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
            if let ControlServerMessage::Diagnostic(DiagnosticFrame::LinkTelemetry {
                rx_kbps: 0,
                ..
            }) = msg
            {
                saw_zero_after_close = true;
            }
        }
    })
    .await
    .expect("关闭活跃推流显示器后应归零 rx_kbps");

    agent.shutdown().await;
}

// =============================================================================
// 7. 修复 3：机型名称友好映射（三处入口）、discovered_headsets 回填与无变更广播不空刷 revision
// =============================================================================

#[test]
fn friendly_headset_name_backfill_and_noop_discovery_revision_stability() {
    let shm_writer = Arc::new(pico_ipc::shm::TrackingShmWriter::create("pico-disc-test").unwrap());
    let (mut core, _rx) = pico_agent::daemon_core::DaemonCore::new(shm_writer);
    let peer_ip = std::net::IpAddr::V4(Ipv4Addr::new(192, 168, 51, 16));

    // 1) 初次发现广播写入条目（display_name 为 None），递增 revision
    let rev0 = core.build_current_state_view().revision;
    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_test0001".to_owned(),
        peer_ip,
        tcp_port: 33263,
        source: pico_agent::discovery::DiscoverySource::UdpBroadcast,
    });
    let state1 = core.build_current_state_view();
    assert_eq!(state1.revision, rev0 + 1);
    assert_eq!(state1.discovered_headsets.len(), 1);
    assert_eq!(state1.discovered_headsets[0].display_name, None);

    // 2) 重复周期广播（peer_ip、port、display_name 均未变）：绝不空刷 revision
    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_test0001".to_owned(),
        peer_ip,
        tcp_port: 33263,
        source: pico_agent::discovery::DiscoverySource::Mdns,
    });
    assert_eq!(
        core.build_current_state_view().revision,
        state1.revision,
        "无实质变化的周期发现广播不得空刷 DaemonStateView.revision"
    );

    // 3) 端口变化应递增 revision
    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_test0001".to_owned(),
        peer_ip,
        tcp_port: 33264,
        source: pico_agent::discovery::DiscoverySource::UdpBroadcast,
    });
    assert_eq!(
        core.build_current_state_view().revision,
        state1.revision + 1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn periodic_discovery_broadcast_preserves_backfilled_name_without_bumping_revision() {
    let shm_writer = Arc::new(pico_ipc::shm::TrackingShmWriter::create("pico-disc-keep").unwrap());
    let (mut core, _rx) = pico_agent::daemon_core::DaemonCore::new(shm_writer);
    let peer_ip = std::net::IpAddr::V4(Ipv4Addr::LOCALHOST);

    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_test0009".to_owned(),
        peer_ip,
        tcp_port: 33263,
        source: pico_agent::discovery::DiscoverySource::UdpBroadcast,
    });
    assert_eq!(
        core.build_current_state_view().discovered_headsets[0].display_name,
        None
    );

    // 接入一个本地回环连接并发送 Ch0 ConnectPeerServiceRequest("swan") 触发回填
    let listener = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let client_task = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
    let (server_stream, peer_addr) = listener.accept().await.unwrap();
    let _client_stream = client_task.await.unwrap();
    let (tx, _rx_in) = tokio::sync::mpsc::channel(16);
    let conn_id = core.allocate_conn_id();
    let handle = pico_agent::protocol_session::attach_tcp_stream(
        conn_id,
        server_stream,
        peer_addr,
        [1; 8],
        false,
        Duration::from_secs(60),
        tx,
    );
    core.attach_new_transport(handle);

    let ch0_pkt = build_connect_peer_service_request(
        1,
        &ConnectPeerServiceRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd_test0009".to_owned(),
                device_name: "swan".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "1.0".to_owned(),
            }),
            service_info: Some(ServiceInfo {
                service_id: "hmd_test0009".to_owned(),
                service_name: "swan".to_owned(),
                service_version: "2.5.6.7".to_owned(),
                service_type: ServiceType::Default.as_i32(),
            }),
            connection_id: "cid_keep".to_owned(),
            session_token: String::new(),
        },
    );
    core.handle_transport_event(pico_agent::protocol_session::TransportInboundEvent::Frame {
        conn_id,
        frame: MuxFrame {
            channel: CHANNEL_CH0,
            payload: ch0_pkt.encode().unwrap(),
        },
    });

    let snap_after_backfill = core.build_current_state_view();
    assert_eq!(
        snap_after_backfill.discovered_headsets[0]
            .display_name
            .as_deref(),
        Some("PICO Space Pro")
    );
    let rev_after_backfill = snap_after_backfill.revision;
    let seen_before = snap_after_backfill.discovered_headsets[0].last_seen;

    tokio::time::sleep(Duration::from_millis(15)).await;

    // 周期发现广播再次到达（display_name: None，同 IP 与端口）：保留友好名、更新 last_seen、绝不空刷 revision
    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_test0009".to_owned(),
        peer_ip,
        tcp_port: 33263,
        source: pico_agent::discovery::DiscoverySource::UdpBroadcast,
    });
    let snap_after_repeat = core.build_current_state_view();
    assert_eq!(snap_after_repeat.revision, rev_after_backfill);
    assert_eq!(
        snap_after_repeat.discovered_headsets[0]
            .display_name
            .as_deref(),
        Some("PICO Space Pro")
    );
    assert!(snap_after_repeat.discovered_headsets[0].last_seen >= seen_before);

    // 端口变更时递增 revision 且仍保留友好名
    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_test0009".to_owned(),
        peer_ip,
        tcp_port: 33299,
        source: pico_agent::discovery::DiscoverySource::Mdns,
    });
    let snap_after_port = core.build_current_state_view();
    assert_eq!(snap_after_port.revision, rev_after_backfill + 1);
    assert_eq!(snap_after_port.discovered_headsets[0].tcp_port, 33299);
    assert_eq!(
        snap_after_port.discovered_headsets[0]
            .display_name
            .as_deref(),
        Some("PICO Space Pro")
    );

    // 顺便测试通过 peer_ip 回填（当 Ch1 ConnectToExternalDeviceRequest 携带不同机型码 a9210 且未匹配 service_id 时）
    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_by_ip_only".to_owned(),
        peer_ip,
        tcp_port: 33270,
        source: pico_agent::discovery::DiscoverySource::UdpBroadcast,
    });
    let listener2 = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let c2 = tokio::spawn(async move { TcpStream::connect(addr2).await.unwrap() });
    let (s2, p2) = listener2.accept().await.unwrap();
    let _c2 = c2.await.unwrap();
    let (tx2, _rx2) = tokio::sync::mpsc::channel(16);
    let cid2 = core.allocate_conn_id();
    let handle2 = pico_agent::protocol_session::attach_tcp_stream(
        cid2,
        s2,
        p2,
        [2; 8],
        false,
        Duration::from_secs(60),
        tx2,
    );
    core.attach_new_transport(handle2);
    // 走 Ch0 AllocateSwitchChannel 进入 Ch1Idle，然后发送 ConnectToExternalDeviceRequest("a9210")
    let alloc_pkt = build_allocate_switch_channel_request(2, SWITCH_NAME_PICO_CONNECT, 1);
    core.handle_transport_event(pico_agent::protocol_session::TransportInboundEvent::Frame {
        conn_id: cid2,
        frame: MuxFrame {
            channel: CHANNEL_CH0,
            payload: alloc_pkt.encode().unwrap(),
        },
    });
    let conn_req_frame = encode_ch1_mux_frame(
        CHANNEL_DEFAULT_PICO_CONNECT,
        &Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(Box::new(
            ConnectToExternalDeviceRequest {
                external_device_info: None,
                connection_type: ConnectionType::Tcp.as_i32(),
                local_address: String::new(),
                peer_address: String::new(),
                is_only_km_reverse_control: false,
                hmd_device_info: Some(DeviceInfo {
                    device_id: "dev_a9210".to_owned(),
                    device_name: "a9210".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "1.0".to_owned(),
                }),
                app_info: None,
            },
        ))),
    )
    .unwrap();
    let mut mut_buf = BytesMut::from(conn_req_frame.as_ref());
    let decoded_mux = try_decode_mux_frame(&mut mut_buf).unwrap().unwrap();
    core.handle_transport_event(pico_agent::protocol_session::TransportInboundEvent::Frame {
        conn_id: cid2,
        frame: decoded_mux,
    });
    let snap_p4u = core.build_current_state_view();
    match &snap_p4u.connection_state {
        ConnectionStateView::AwaitingWirelessConfirm(pending) => {
            assert_eq!(pending.hmd_name, "PICO 4 Ultra");
        }
        other => panic!("期望 AwaitingWirelessConfirm(PICO 4 Ultra), 实际: {other:?}"),
    }
    let ip_entry = snap_p4u
        .discovered_headsets
        .iter()
        .find(|d| d.service_id == "hmd_by_ip_only")
        .unwrap();
    assert_eq!(ip_entry.display_name.as_deref(), Some("PICO 4 Ultra"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headset_friendly_name_applied_across_ch0_and_ch1_and_preserved_across_broadcasts() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        confirm_wireless_connect: false,
        ..HostConnectPolicy::default()
    });
    let agent = start_agent_runtime(cfg).await.unwrap();

    // 1) 通过 19B 手动探测先让头显进入 discovered_headsets（display_name 初始为 None）
    let mut probe_stream = TcpStream::connect(agent.manual_probe_addr).await.unwrap();
    let fake_hmd_listener =
        TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
    let fake_hmd_port = fake_hmd_listener.local_addr().unwrap().port();
    let probe_bytes = ManualIpProbe {
        remote_service_id: "hmd_testswan".to_owned(),
        headset_tcp_port: fake_hmd_port,
    }
    .encode();
    probe_stream.write_all(&probe_bytes).await.unwrap();
    drop(probe_stream);

    let (tcp_stream, _) = tokio::time::timeout(Duration::from_secs(2), fake_hmd_listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut hmd = MockHeadsetConn::new(tcp_stream);
    let _ = hmd.recv_frame().await; // PRC1

    // 2) Ch0 ConnectPeerServiceRequest 携带原始代号 "swan" -> 映射为 "PICO Space Pro" 并立即回填 discovered_headsets
    hmd.send_ch0(&build_connect_peer_service_request(
        1,
        &ConnectPeerServiceRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd_testswan".to_owned(),
                device_name: "swan".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "1.0".to_owned(),
            }),
            service_info: Some(ServiceInfo {
                service_id: "hmd_testswan".to_owned(),
                service_name: "swan".to_owned(),
                service_version: "2.5.6.7".to_owned(),
                service_type: ServiceType::Default.as_i32(),
            }),
            connection_id: "conn_swan_1".to_owned(),
            session_token: String::new(),
        },
    ))
    .await;

    // 完成 Ch0 Switch 通道分配
    let mut alloc_sent = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let f = hmd.recv_frame().await;
            if f.channel == CHANNEL_CH0
                && let Ok(Ch0Packet::Request { cmd, seq, payload }) = Ch0Packet::decode(&f.payload)
                && cmd == CMD_PROCESS_SERVICE_REQUEST
            {
                let alloc = decode_allocate_switch_channel(payload.as_ref()).unwrap();
                assert_eq!(alloc.service_name, SWITCH_NAME_PICO_CONNECT);
                hmd.send_ch0(&build_allocate_switch_channel_response(seq))
                    .await;
                if !alloc_sent {
                    alloc_sent = true;
                    hmd.send_ch0(&build_allocate_switch_channel_request(
                        2,
                        SWITCH_NAME_PICO_CONNECT,
                        1,
                    ))
                    .await;
                }
            } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
                break; // ResetConnectPermissionEvent
            }
        }
    })
    .await
    .unwrap();

    // 验证 Ch0 握手已将 discovered_headsets 回填为 "PICO Space Pro"
    let snap_after_ch0 = agent.state_rx.borrow().clone();
    let entry = snap_after_ch0
        .discovered_headsets
        .iter()
        .find(|d| d.service_id == "hmd_testswan")
        .expect("discovered_headsets 应包含 hmd_testswan");
    assert_eq!(entry.display_name.as_deref(), Some("PICO Space Pro"));

    // 3) Ch1 ApplyConnectPermissionRequest 携带型号码 "B3110"，ConnectToExternalDeviceRequest 携带 "swan"
    hmd.send_ch1(&Ch1EventEnvelope::PreAuth(
        PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd_testswan".to_owned(),
                device_name: "B3110".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "1.0".to_owned(),
            }),
            connection_type: ConnectionType::Tcp.as_i32(),
            token: String::new(),
        }),
    ))
    .await;
    let _ = hmd.recv_next_ch1().await; // ApplyConnectPermissionResponse

    hmd.send_ch1(&Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(
        Box::new(ConnectToExternalDeviceRequest {
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            local_address: String::new(),
            peer_address: String::new(),
            is_only_km_reverse_control: false,
            hmd_device_info: Some(DeviceInfo {
                device_id: "hmd_testswan".to_owned(),
                device_name: "swan".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "1.0".to_owned(),
            }),
            app_info: None,
        }),
    )))
    .await;
    let _ = hmd.recv_next_ch1().await; // ConnectResponse
    let _ = hmd.recv_next_ch1().await; // UpdateGameEnvState

    let snap_auth = agent.state_rx.borrow().clone();
    match &snap_auth.connection_state {
        ConnectionStateView::Authorized(session) => {
            assert_eq!(session.hmd_name, "PICO Space Pro");
        }
        other => panic!("期望 Authorized(PICO Space Pro), 实际: {other:?}"),
    }

    // 4) 再次发送相同 19B 发现报文（不含名称）-> 不覆盖已回填的 display_name 且不空刷 revision（注：19B 会触发新拨号，先验证无变更前已保留友好名）
    let rev_before = snap_auth.revision;
    assert_eq!(
        snap_auth
            .discovered_headsets
            .iter()
            .find(|d| d.service_id == "hmd_testswan")
            .and_then(|d| d.display_name.as_deref()),
        Some("PICO Space Pro")
    );
    assert!(rev_before > 0);

    agent.shutdown().await;
}

// =============================================================================
// 8. 审查回归：P1-1 快速重连位姿/帧数隔离、P1-4 停服异步排空业务断开帧、P2-2 空 display_id 门控
// =============================================================================

#[test]
fn session_disconnect_and_rapid_reconnect_within_1s_reset_pose_count_and_zero_hz() {
    use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
    use pico_ipc::shm::{
        MotionPoseState, PoseFrameData, Posef, Quatf, TrackingShmReader, TrackingShmWriter, Vec3f,
    };
    use std::os::fd::AsFd;

    let shm_writer = Arc::new(TrackingShmWriter::create("pico-rapid-reconnect").unwrap());
    let ro_fd = shm_writer.export_readonly_fd().unwrap();
    let shm_reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();
    let (mut core, _rx) = pico_agent::daemon_core::DaemonCore::new(Arc::clone(&shm_writer));

    // 1) 第 1 轮已授权会话发布新鲜位姿 -> 正常上报 90.0 Hz 与累计 1 帧
    let conn_1 = core.allocate_conn_id();
    let grant_1 = core.media_gate.grant();
    let g1 = grant_1.generation();
    let session_1 = AuthorizedSession::new(
        "PICO Space Pro".to_owned(),
        "192.168.51.16".to_owned(),
        grant_1,
        Arc::clone(&shm_writer),
    );
    core.replace_connection(ConnectionSlot::Authorized {
        conn_id: conn_1,
        session: session_1,
    });
    shm_writer.publish_pose(
        g1,
        &PoseFrameData {
            sample_time: MonotonicNs::now(),
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: Quatf {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    },
                    position: Vec3f {
                        x: 0.42,
                        y: 1.65,
                        z: -0.3,
                    },
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: Vec3f::default(),
                flags: 0x0F,
            },
            ..PoseFrameData::default()
        },
    );
    let view_r1 = core.build_tracking_telemetry_view();
    assert!(view_r1.hmd_online);
    assert_eq!(view_r1.published_pose_count, 1);
    assert!(view_r1.tracking_hz > 89.0);

    // 2) 断开会话：SHM 与 DaemonCore 遥测视图均归零 published_pose_count、清空最新位姿并归零 tracking_hz
    core.replace_connection(ConnectionSlot::Disconnected);
    assert_eq!(shm_reader.read_link_telemetry().session_gen, 0);
    assert_eq!(shm_reader.read_link_telemetry().published_pose_count, 0);
    assert!(shm_reader.read_latest_pose().is_none());
    let view_disc = core.build_tracking_telemetry_view();
    assert_eq!(view_disc.session_generation, 0);
    assert!(!view_disc.hmd_online);
    assert_eq!(view_disc.published_pose_count, 0);
    assert_eq!(view_disc.tracking_hz, 0.0);
    assert_eq!(view_disc.hmd_position, [0.0, 0.0, 0.0]);

    // 3) 1 秒内快速重连进入第 2 轮 Authorized（零新位姿）：绝不暴露第 1 轮旧位姿或假报 90.0 Hz
    let conn_2 = core.allocate_conn_id();
    let grant_2 = core.media_gate.grant();
    let g2 = grant_2.generation();
    let session_2 = AuthorizedSession::new(
        "PICO Space Pro".to_owned(),
        "192.168.51.16".to_owned(),
        grant_2,
        Arc::clone(&shm_writer),
    );
    core.replace_connection(ConnectionSlot::Authorized {
        conn_id: conn_2,
        session: session_2,
    });
    assert!(shm_reader.read_latest_pose().is_none());
    assert_eq!(shm_reader.read_link_telemetry().published_pose_count, 0);
    let view_r2_empty = core.build_tracking_telemetry_view();
    assert_eq!(view_r2_empty.session_generation, g2);
    assert!(!view_r2_empty.hmd_online);
    assert_eq!(view_r2_empty.published_pose_count, 0);
    assert_eq!(view_r2_empty.tracking_hz, 0.0);

    // 4) 第 2 轮发布新位姿后正常恢复
    shm_writer.publish_pose(
        g2,
        &PoseFrameData {
            sample_time: MonotonicNs::now(),
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: Quatf {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    },
                    position: Vec3f {
                        x: -0.18,
                        y: 1.70,
                        z: 0.05,
                    },
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: Vec3f::default(),
                flags: 0x0F,
            },
            ..PoseFrameData::default()
        },
    );
    let view_r2 = core.build_tracking_telemetry_view();
    assert!(view_r2.hmd_online);
    assert_eq!(view_r2.published_pose_count, 1);
    assert!(view_r2.tracking_hz > 89.0);
    assert!((view_r2.hmd_position[0] - (-0.18)).abs() < 1e-6);
}

#[test]
fn mark_display_streaming_started_ignores_empty_display_ids() {
    use pico_agent::connection_slot::AuthorizedSession;
    use pico_agent::media_gate::MediaSessionGate;
    use pico_ipc::shm::TrackingShmWriter;

    let shm = Arc::new(TrackingShmWriter::create("pico-empty-display-id").unwrap());
    let gate = Arc::new(MediaSessionGate::new());
    let mut session = AuthorizedSession::new(
        "PICO Space Pro".to_owned(),
        "192.168.51.16".to_owned(),
        gate.grant(),
        shm,
    );

    // 全空 display_id 或空列表不得误开 video_streaming_active
    session.mark_display_streaming_started(&[]);
    assert!(!session.video_streaming_active);
    assert!(!session.has_active_video_stream());

    session.mark_display_streaming_started(&[String::new(), "".to_owned()]);
    assert!(!session.video_streaming_active);
    assert!(!session.has_active_video_stream());
    assert!(session.active_streaming_displays.is_empty());

    // 包含有效 display_id 时开启推流，且可被 CloseDisplayRequest 准确复位
    session.mark_display_streaming_started(&["".to_owned(), "pico_phys_0".to_owned()]);
    assert!(session.video_streaming_active);
    assert!(session.has_active_video_stream());
    assert_eq!(session.active_streaming_displays.len(), 1);

    let (_, stopped) = session.handle_close_display(&CloseDisplayRequest {
        request_id: "req-close-phys0".to_owned(),
        display_id: vec!["pico_phys_0".to_owned()],
    });
    assert!(stopped);
    assert!(!session.video_streaming_active);
    assert!(!session.has_active_video_stream());
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_agent_flushes_disconnect_and_wireless_reject_frames_to_peer_tcp() {
    async fn recv_all_ch1_until_eof(hmd: &mut MockHeadsetConn) -> Vec<Ch1EventEnvelope> {
        let mut events = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                while let Some(frame) = try_decode_mux_frame(&mut hmd.buf).unwrap() {
                    if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT {
                        events.push(decode_ch1_event(&frame.payload).unwrap());
                    }
                }
                let mut tmp = [0u8; 8192];
                match hmd.stream.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => hmd.buf.extend_from_slice(&tmp[..n]),
                    Err(_) => break,
                }
            }
        })
        .await
        .expect("等待模拟头显读完停服断开报文并收到 EOF 超时");
        events
    }

    // 场景 A：Authorized 连接态触发 ShutdownAgent -> 模拟头显 TCP 对端必须在关闭前真实收到 DisconnectFromPeerDeviceRequest
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = test_runtime_config(&tmp);
        cfg.initial_connect_policy = Some(HostConnectPolicy {
            confirm_wireless_connect: false,
            ..HostConnectPolicy::default()
        });
        let mut agent = start_agent_runtime(cfg).await.unwrap();

        let gui_stream = UnixStream::connect(agent.runtime_paths.gui_socket())
            .await
            .unwrap();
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

        let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
        let mut hmd = MockHeadsetConn::new(tcp);
        hmd.complete_ch0_handshake("hmd_shut_auth", 1).await;
        let _ = hmd.apply_permission("").await;
        hmd.send_connect_request().await;
        let _ = hmd.recv_next_ch1().await; // ConnectResponse(Connected)
        let _ = hmd.recv_next_ch1().await; // UpdateGameEnvState

        write_control_frame(
            &mut gui_w,
            &ControlClientMessage::Request {
                request_id: 701,
                command: ControlCommand::ShutdownAgent,
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match read_control_frame::<_, ControlServerMessage>(&mut gui_r)
                    .await
                    .unwrap()
                {
                    ControlServerMessage::Response {
                        request_id: 701,
                        result,
                    } => {
                        assert!(result.is_ok());
                        break;
                    }
                    _ => continue,
                }
            }
        })
        .await
        .expect("应先收到 ShutdownAgent 确认响应");

        tokio::time::timeout(Duration::from_secs(3), agent.wait_stopped())
            .await
            .expect("agent 应在停服排空后优雅退出");

        let ch1_events = recv_all_ch1_until_eof(&mut hmd).await;
        assert!(
            ch1_events.iter().any(|ev| matches!(
                ev,
                Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(_))
            )),
            "Authorized 态停服时头显 TCP 对端必须在关闭前收到 DisconnectFromPeerDeviceRequest，实际收到: {ch1_events:?}"
        );
    }

    // 场景 B：AwaitingWirelessConfirm 态触发 ShutdownAgent -> 模拟头显 TCP 对端必须在关闭前收到无线拒绝双帧
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = test_runtime_config(&tmp);
        cfg.initial_connect_policy = Some(HostConnectPolicy {
            confirm_wireless_connect: true,
            ..HostConnectPolicy::default()
        });
        let mut agent = start_agent_runtime(cfg).await.unwrap();

        let gui_stream = UnixStream::connect(agent.runtime_paths.gui_socket())
            .await
            .unwrap();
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

        let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
        let mut hmd = MockHeadsetConn::new(tcp);
        hmd.complete_ch0_handshake("hmd_shut_wait", 1).await;
        let _ = hmd.apply_permission("").await;
        hmd.send_connect_request().await;

        let mut state_rx = agent.state_rx.clone();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(
                    state_rx.borrow().connection_state,
                    ConnectionStateView::AwaitingWirelessConfirm(_)
                ) {
                    break;
                }
                state_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("应进入 AwaitingWirelessConfirm 状态");

        write_control_frame(
            &mut gui_w,
            &ControlClientMessage::Request {
                request_id: 702,
                command: ControlCommand::ShutdownAgent,
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match read_control_frame::<_, ControlServerMessage>(&mut gui_r)
                    .await
                    .unwrap()
                {
                    ControlServerMessage::Response {
                        request_id: 702,
                        result,
                    } => {
                        assert!(result.is_ok());
                        break;
                    }
                    _ => continue,
                }
            }
        })
        .await
        .expect("应先收到 ShutdownAgent 确认响应");

        tokio::time::timeout(Duration::from_secs(3), agent.wait_stopped())
            .await
            .expect("agent 应在停服排空后优雅退出");

        let ch1_events = recv_all_ch1_until_eof(&mut hmd).await;
        let saw_reject_resp = ch1_events.iter().any(|ev| {
            matches!(
                ev,
                Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(resp))
                    if resp.result.as_ref().is_some_and(|r| r.result_code != 0)
                        && resp.state_type == PicoConnectState::Idle.as_i32()
            )
        });
        let saw_idle_state = ch1_events.iter().any(|ev| {
            matches!(
                ev,
                Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(ev))
                    if ev.state_type == PicoConnectState::Idle.as_i32()
            )
        });
        assert!(
            saw_reject_resp && saw_idle_state,
            "AwaitingWirelessConfirm 态停服时头显 TCP 对端必须在关闭前收到无线拒绝双帧（ConnectResponse(Failed, Idle) + UpdateDeviceState(Idle)），实际收到: {ch1_events:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_inbound_silence_timeout_disconnects_and_releases_inputs_while_active_traffic_stays_connected()
 {
    use pico_agent::desktop_input::{DesktopInputBackend, DesktopInputTier, DisplayTargetGeometry};
    use pico_agent::host_input_capture::{
        CustomHostCaptureBackend, HostCaptureDeactivateReason, HostInputCaptureEvent,
        HostInputEventSink,
    };
    use pico_protocol::ch0::build_keep_alive_request;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Default)]
    struct TimeoutTestCaptureState {
        active: AtomicBool,
        session_ready: AtomicBool,
    }
    struct TimeoutTestCaptureBackend {
        state: Arc<TimeoutTestCaptureState>,
        sink_slot: Arc<std::sync::Mutex<Option<Arc<dyn HostInputEventSink>>>>,
    }
    impl CustomHostCaptureBackend for TimeoutTestCaptureBackend {
        fn on_attach_sink(&mut self, sink: Arc<dyn HostInputEventSink>) {
            *self.sink_slot.lock().unwrap() = Some(sink);
        }
        fn on_configure_edge_push(&mut self, enabled: bool) {
            self.state.session_ready.store(enabled, Ordering::Release);
        }
        fn on_enter_pch(&mut self, _keyboard_forward: bool, _sink: &dyn HostInputEventSink) {
            self.state.active.store(true, Ordering::Release);
        }
        fn on_exit_pch(
            &mut self,
            _remote: bool,
            reason: HostCaptureDeactivateReason,
            sink: &dyn HostInputEventSink,
        ) {
            self.state.active.store(false, Ordering::Release);
            sink.emit(HostInputCaptureEvent::Deactivated {
                reason,
                released_buttons: Vec::new(),
                released_keys: Vec::new(),
                emit_keyboard_reset: false,
                emit_pch_inactive: false,
            });
        }
    }

    struct CountingReleaseDesktopInput {
        release_all_calls: Arc<AtomicUsize>,
    }
    impl DesktopInputBackend for CountingReleaseDesktopInput {
        fn tier(&self) -> DesktopInputTier {
            DesktopInputTier::Custom
        }
        fn update_displays(&mut self, _displays: &[DisplayTargetGeometry]) {}
        fn motion_absolute(
            &mut self,
            _display_id: &str,
            _norm_x: f32,
            _norm_y: f32,
        ) -> Result<(), String> {
            Ok(())
        }
        fn motion_relative(&mut self, _dx: f32, _dy: f32) -> Result<(), String> {
            Ok(())
        }
        fn pointer_button(&mut self, _evdev_button: u32, _pressed: bool) -> Result<(), String> {
            Ok(())
        }
        fn pointer_scroll(&mut self, _dx: f32, _dy: f32) -> Result<(), String> {
            Ok(())
        }
        fn key(&mut self, _evdev_key: u16, _pressed: bool) -> Result<(), String> {
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), String> {
            self.release_all_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let capture_state = Arc::new(TimeoutTestCaptureState::default());
    let timeout_pch_sink: Arc<std::sync::Mutex<Option<Arc<dyn HostInputEventSink>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let release_all_calls = Arc::new(AtomicUsize::new(0));
    let mut cfg = test_runtime_config(&tmp);
    cfg.ch0_keepalive_interval = Duration::from_millis(40);
    cfg.session_inbound_timeout = Duration::from_millis(240);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: false,
        auto_connect: false,
        auto_km_reverse_control: true,
    });
    cfg.desktop_input_backend = Some(Box::new(CountingReleaseDesktopInput {
        release_all_calls: Arc::clone(&release_all_calls),
    }));
    cfg.host_input_capture_backend = Some(Box::new(TimeoutTestCaptureBackend {
        state: Arc::clone(&capture_state),
        sink_slot: Arc::clone(&timeout_pch_sink),
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();
    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_timeout_test", 1).await;
    let _ = hmd.apply_permission("").await;
    hmd.send_connect_request().await;
    let _ = hmd.recv_next_ch1().await;
    let _ = hmd.recv_next_ch1().await;

    // 1) Normal inbound Ch0 KeepAlive frames keep the session alive well past the 240ms threshold.
    for seq in 100..106 {
        tokio::time::sleep(Duration::from_millis(75)).await;
        let ka = build_keep_alive_request(
            seq,
            &KeepAliveMessage {
                timestamp_ms: seq as u64 * 100,
                service_id: "hmd_timeout_test".to_owned(),
                connection_id: "conn_live".to_owned(),
                service_version: pico_protocol::messages::DEFAULT_SERVICE_VERSION.to_owned(),
            },
        );
        hmd.send_ch0(&ka).await;
    }
    assert!(
        matches!(
            agent.state_rx.borrow().connection_state,
            ConnectionStateView::Authorized(_)
        ),
        "session with normal inbound frames MUST NOT falsely time out"
    );

    // 2) With auto_km_reverse_control=true, authorizing the session delivers the config in
    //    ConnectToExternalDeviceResponse WITHOUT unilaterally locking the host mouse before the
    //    headset sends PCHActiveEvent(true) (official S01_r02 f#100 -> f#101).
    let _timeout_sink = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(s) = timeout_pch_sink.lock().unwrap().clone() {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timeout capture backend must attach sink");
    assert!(
        !capture_state.active.load(Ordering::Acquire),
        "PC must not unilaterally grab host mouse before headset sends PCHActiveEvent(true)"
    );
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
        pico_protocol::messages::PchActiveEvent {
            active: true,
            show_cursor: false,
        },
    )))
    .await;
    let _ = hmd.recv_next_ch1().await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if capture_state.active.load(Ordering::Acquire) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("headset PCHActiveEvent(true) must enter State B on authorized session");

    let releases_before_timeout = release_all_calls.load(Ordering::Acquire);

    // Stop sending ANY frames from the headset while keeping the TCP stream object alive.
    let mut state_rx = agent.state_rx.clone();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(
                state_rx.borrow().connection_state,
                ConnectionStateView::Disconnected
            ) {
                break;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("silent half-open session must be proactively disconnected on inbound timeout");

    // HostInputCapture must be released & desktop_input.release_all_pressed() must have executed!
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if !capture_state.active.load(Ordering::Acquire)
                && !capture_state.session_ready.load(Ordering::Acquire)
                && release_all_calls.load(Ordering::Acquire) > releases_before_timeout
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timeout teardown must release HostInputCapture and call desktop_input.release_all_pressed()");

    // Underlying TCP socket must be closed (peer observes EOF).
    let eof_reached = tokio::time::timeout(Duration::from_secs(1), async {
        let mut buf = [0u8; 256];
        loop {
            match hmd.stream.read(&mut buf).await {
                Ok(0) | Err(_) => return true,
                Ok(_) => continue,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        eof_reached,
        "half-open TCP socket must be closed by server on inbound timeout"
    );

    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vr_entry_handshake_game_env_steamvr_state_and_auto_openxr_session_transitions() {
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
            other_ev => panic!("期望 ApplyConnectPermissionResponse(Connected)，实际: {other_ev:?}"),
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
            other_ev => panic!("期望 ConnectResponse(INVALID_PEER_CONNECT_STATE)，实际: {other_ev:?}"),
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
