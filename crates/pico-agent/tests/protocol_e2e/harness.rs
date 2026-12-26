use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::BytesMut;
use ksni::{MenuItem, Tray};
use pico_agent::audio::{AudioError, AudioIoBackend};
use pico_agent::connection_slot::VirtualDisplayCleanup;
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::gui_ipc::{read_control_frame, write_control_frame};
use pico_agent::runtime::AgentRuntimeConfig;
use pico_agent::tray::{PicoAgentKsniTray, TrayBackend, TrayMenuSnapshot};
use pico_ipc::control::{
    ControlClientMessage, ControlHandshake, ControlServerMessage, DiagnosticLogLevel,
    VirtualDisplayDesc,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::version::IpcVersion;
use pico_protocol::ch0::{
    CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PDC, SWITCH_NAME_PICO_CONNECT,
    build_allocate_switch_channel_request, build_allocate_switch_channel_response,
    build_connect_peer_service_request, decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, MuxFrame, try_decode_mux_frame,
};
use pico_protocol::messages::{
    ApplyConnectPermissionRequest, ConnectPeerServiceRequest, ConnectToExternalDeviceRequest,
    ConnectionType, DeviceInfo, PicoConnectState, RESULT_CODE_INIT_CONNECT_PERMISSION, ServiceInfo,
    ServiceType,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};

#[derive(Debug, Default)]
pub(crate) struct MockAudioBackend {
    pub(crate) virtual_mic_writes: Arc<Mutex<Vec<Vec<u8>>>>,
    pub(crate) stop_count: Arc<Mutex<u32>>,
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
pub(crate) struct MockVirtualDisplayTracker {
    pub(crate) created: Mutex<Vec<String>>,
    pub(crate) closed: Mutex<Vec<String>>,
    pub(crate) torndown: Mutex<Vec<String>>,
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
pub(crate) struct MockTrayBackend {
    pub(crate) history: Arc<Mutex<Vec<TrayMenuSnapshot>>>,
}

impl TrayBackend for MockTrayBackend {
    fn is_host_registered(&self) -> bool {
        true
    }
    fn update_menu(&mut self, snapshot: &TrayMenuSnapshot) {
        self.history.lock().unwrap().push(snapshot.clone());
    }
}

pub(crate) struct MockHeadsetConn {
    pub(crate) stream: TcpStream,
    pub(crate) buf: BytesMut,
}

impl MockHeadsetConn {
    pub(crate) fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            buf: BytesMut::with_capacity(64 * 1024),
        }
    }

    pub(crate) async fn send_bytes(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
        self.stream.flush().await.unwrap();
    }

    pub(crate) async fn send_ch0(&mut self, pkt: &Ch0Packet) {
        let raw = pkt.encode_mux_frame().unwrap();
        self.send_bytes(&raw).await;
    }

    pub(crate) async fn send_ch1(&mut self, env: &Ch1EventEnvelope) {
        let raw = encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, env).unwrap();
        self.send_bytes(&raw).await;
    }

    pub(crate) async fn recv_frame(&mut self) -> MuxFrame {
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

    pub(crate) async fn recv_next_ch1(&mut self) -> Ch1EventEnvelope {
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

    pub(crate) async fn complete_ch0_handshake(&mut self, hmd_service_id: &str, pdc_channel: u32) {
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

    pub(crate) async fn apply_permission(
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

    pub(crate) async fn send_connect_request(&mut self) {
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

pub(crate) fn test_runtime_config(tmp: &tempfile::TempDir) -> AgentRuntimeConfig {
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
    cfg.gui_launch_spec = GuiLaunchSpec::disabled();
    cfg.ch0_keepalive_interval = Duration::from_millis(80);
    cfg.shm_name = format!("pico-e2e-{}", std::process::id());
    cfg
}

pub(crate) async fn connect_gui_client(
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

pub(crate) fn ksni_menu_disconnect_enabled(tray: &PicoAgentKsniTray) -> bool {
    for item in tray.menu() {
        if let MenuItem::Standard(std_item) = item
            && (std_item.label == "断开连接" || std_item.label == "拒绝无线连接")
        {
            return std_item.enabled;
        }
    }
    panic!("ksni 菜单中未找到断开连接菜单项");
}
