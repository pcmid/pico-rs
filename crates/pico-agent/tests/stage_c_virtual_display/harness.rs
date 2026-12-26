use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pico_agent::capabilities::{PhysicalDisplayInfo, PhysicalDisplayMode};
use pico_agent::clipboard::{ClipboardBackend, ClipboardError};
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::desktop_capture::{CapturedDesktopFrame, CapturedFrameBacking, DesktopCaptureTier};
use pico_agent::desktop_input::{DesktopInputBackend, DesktopInputTier, DisplayTargetGeometry};
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::runtime::AgentRuntimeConfig;
use pico_agent::tray::{TrayBackend, TrayMenuSnapshot};
use pico_agent::virtual_display::{
    ReadyWaylandOutput, VirtualDisplayError, WaylandOutputReadinessWaiter,
};
use pico_agent::wireless_stream::DesktopFrameProvider;
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::time::MonotonicNs;
use pico_protocol::ch0::{
    CMD_CONNECT_PEER_SERVICE, CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PDC,
    SWITCH_NAME_PICO_CONNECT, build_allocate_switch_channel_request,
    build_allocate_switch_channel_response, build_connect_peer_service_request,
    decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::clipboard::{NormalizedClipboard, RawClipboardCandidate};
use pico_protocol::config::{HostConnectPolicy, VerificationMode};
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, MuxFrame, Prc1Preamble, try_decode_mux_frame,
};
use pico_protocol::messages::{
    ApplyConnectPermissionRequest, ConnectPeerServiceRequest, ConnectToExternalDeviceRequest,
    ConnectionType, DEFAULT_APP_VERSION_CODE, DEFAULT_APP_VERSION_NAME, DEFAULT_SERVICE_VERSION,
    DeviceInfo, PicoConnectAppInfo, ServiceInfo, ServiceType,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

// =============================================================================
// Shared test stubs & mock headset client
// =============================================================================

#[derive(Debug)]
pub(crate) struct NullClipboard;
impl ClipboardBackend for NullClipboard {
    fn is_available(&self) -> bool {
        false
    }
    fn read_candidates(&self) -> Result<Vec<RawClipboardCandidate>, ClipboardError> {
        Ok(Vec::new())
    }
    fn write_normalized(&self, _: &NormalizedClipboard) -> Result<(), ClipboardError> {
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct NullTray;
impl TrayBackend for NullTray {
    fn is_host_registered(&self) -> bool {
        true
    }
    fn update_menu(&mut self, _: &TrayMenuSnapshot) {}
}

#[derive(Debug)]
pub(crate) struct NullAudio;
impl pico_agent::audio::AudioIoBackend for NullAudio {
    fn is_available(&self) -> bool {
        false
    }
    fn stop_streams(&mut self) {}
}

#[derive(Debug, Default)]
pub(crate) struct RecordingDesktopInputBackend {
    pub(crate) displays_updates: Arc<Mutex<Vec<Vec<DisplayTargetGeometry>>>>,
    pub(crate) abs_motions: Arc<Mutex<Vec<(String, f32, f32)>>>,
}

impl DesktopInputBackend for RecordingDesktopInputBackend {
    fn tier(&self) -> DesktopInputTier {
        DesktopInputTier::Custom
    }
    fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
        self.displays_updates
            .lock()
            .unwrap()
            .push(displays.to_vec());
    }
    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        self.abs_motions
            .lock()
            .unwrap()
            .push((display_id.to_owned(), norm_x, norm_y));
        Ok(())
    }
    fn motion_relative(&mut self, _: f32, _: f32) -> Result<(), String> {
        Ok(())
    }
    fn pointer_button(&mut self, _: u32, _: bool) -> Result<(), String> {
        Ok(())
    }
    fn pointer_scroll(&mut self, _: f32, _: f32) -> Result<(), String> {
        Ok(())
    }
    fn key(&mut self, _: u16, _: bool) -> Result<(), String> {
        Ok(())
    }
    fn release_all(&mut self) -> Result<(), String> {
        Ok(())
    }
}

pub(crate) struct SyntheticTestFrameProvider {
    pub(crate) sent: u32,
}

impl DesktopFrameProvider for SyntheticTestFrameProvider {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedDesktopFrame>, String> {
        if self.sent >= 3 {
            thread::sleep(timeout.min(Duration::from_millis(15)));
            return Ok(None);
        }
        self.sent += 1;
        let side = 64u32;
        let pixels = [20u8, 180u8, 90u8, 255u8].repeat((side * side) as usize);
        Ok(Some(CapturedDesktopFrame {
            tier: DesktopCaptureTier::WlrScreencopy,
            width: side,
            height: side,
            timestamp_ns: MonotonicNs::now(),
            damage_rects: Vec::new(),
            backing: CapturedFrameBacking::CpuPixels {
                pixels,
                stride_bytes: side * 4,
                vk_format: ash::vk::Format::R8G8B8A8_UNORM,
                swap_rb: false,
                flip_y: false,
            },
        }))
    }
}

pub(crate) struct MockHeadsetClient {
    pub(crate) stream: TcpStream,
    buf: BytesMut,
}

impl MockHeadsetClient {
    pub(crate) async fn connect_and_authorize(addr: SocketAddr) -> Self {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let preamble = Prc1Preamble::new([0xC1, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8]);
        stream.write_all(&preamble.encode_frame()).await.unwrap();

        let connect_req = ConnectPeerServiceRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd_stage_c_01".to_owned(),
                device_name: "PICO 4 Ultra".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "5.13.0".to_owned(),
            }),
            service_info: Some(ServiceInfo {
                service_id: "hmd_svc".to_owned(),
                service_name: "PICOConnect".to_owned(),
                service_version: DEFAULT_SERVICE_VERSION.to_owned(),
                service_type: ServiceType::StreamingServiceMrExternal.as_i32(),
            }),
            connection_id: String::new(),
            session_token: String::new(),
        };
        let req_pkt = build_connect_peer_service_request(1, &connect_req);
        stream
            .write_all(&req_pkt.encode_mux_frame().unwrap())
            .await
            .unwrap();

        let mut client = Self {
            stream,
            buf: BytesMut::with_capacity(8192),
        };

        let mut got_connect_resp = false;
        let mut got_pc_alloc = false;
        while !(got_connect_resp && got_pc_alloc) {
            let f = client.recv_frame().await;
            if f.channel == CHANNEL_CH0 {
                match Ch0Packet::decode(&f.payload).unwrap() {
                    Ch0Packet::Response { seq: 1, .. } => {
                        got_connect_resp = true;
                        let a1 =
                            build_allocate_switch_channel_request(2, SWITCH_NAME_PICO_CONNECT, 1);
                        let a2 = build_allocate_switch_channel_request(3, SWITCH_NAME_PDC, 2);
                        client
                            .stream
                            .write_all(&a1.encode_mux_frame().unwrap())
                            .await
                            .unwrap();
                        client
                            .stream
                            .write_all(&a2.encode_mux_frame().unwrap())
                            .await
                            .unwrap();
                    }
                    Ch0Packet::Request { cmd, seq, payload }
                        if cmd == CMD_PROCESS_SERVICE_REQUEST =>
                    {
                        let _ = decode_allocate_switch_channel(&payload);
                        let ack = build_allocate_switch_channel_response(seq);
                        client
                            .stream
                            .write_all(&ack.encode_mux_frame().unwrap())
                            .await
                            .unwrap();
                        got_pc_alloc = true;
                    }
                    _ => {}
                }
            }
        }
        let _ = CMD_CONNECT_PEER_SERVICE;

        // Pre-auth Guest handshake
        client
            .send_ch1(&Ch1EventEnvelope::PreAuth(
                PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
                    device_info: Some(DeviceInfo {
                        device_id: "hmd_stage_c_01".to_owned(),
                        device_name: "PICO 4 Ultra".to_owned(),
                        device_os_type: "Android".to_owned(),
                        device_version: "5.13.0".to_owned(),
                    }),
                    connection_type: ConnectionType::Tcp.as_i32(),
                    token: String::new(),
                }),
            ))
            .await;
        let _ = client.recv_ch1().await;

        client
            .send_ch1(&Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(
                Box::new(ConnectToExternalDeviceRequest {
                    external_device_info: None,
                    connection_type: ConnectionType::Tcp.as_i32(),
                    local_address: "127.0.0.1".to_owned(),
                    peer_address: "127.0.0.1".to_owned(),
                    is_only_km_reverse_control: false,
                    hmd_device_info: Some(DeviceInfo {
                        device_id: "hmd_stage_c_01".to_owned(),
                        device_name: "PICO 4 Ultra".to_owned(),
                        device_os_type: "Android".to_owned(),
                        device_version: "5.13.0".to_owned(),
                    }),
                    app_info: Some(PicoConnectAppInfo {
                        app_version_code: DEFAULT_APP_VERSION_CODE,
                        app_version_name: DEFAULT_APP_VERSION_NAME.to_owned(),
                        platform_type: "Android".to_owned(),
                        platform_version_name: "14".to_owned(),
                        cpu_model: String::new(),
                        memory_size: String::new(),
                        graphics_card: String::new(),
                    }),
                }),
            )))
            .await;
        // Wait for ConnectResponse + UpdateGameEnvState (drain any initial pre-auth state events)
        loop {
            if matches!(
                client.recv_ch1().await,
                Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(_))
            ) {
                break;
            }
        }
        client
    }

    pub(crate) async fn send_ch1(&mut self, env: &Ch1EventEnvelope) {
        let bytes = encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, env).unwrap();
        self.stream.write_all(&bytes).await.unwrap();
    }

    pub(crate) async fn recv_frame(&mut self) -> MuxFrame {
        loop {
            if let Some(frame) = try_decode_mux_frame(&mut self.buf).unwrap() {
                return frame;
            }
            let mut tmp = [0u8; 4096];
            let n = self.stream.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected TCP EOF while waiting for mux frame");
            self.buf.extend_from_slice(&tmp[..n]);
        }
    }

    pub(crate) async fn recv_ch1(&mut self) -> Ch1EventEnvelope {
        loop {
            let f = self.recv_frame().await;
            if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
                return decode_ch1_event(&f.payload).unwrap();
            }
        }
    }

    pub(crate) async fn try_recv_ch1(&mut self, timeout: Duration) -> Option<Ch1EventEnvelope> {
        tokio::time::timeout(timeout, self.recv_ch1()).await.ok()
    }
}

pub(crate) fn base_isolated_config(tmp: &tempfile::TempDir, name: &str) -> AgentRuntimeConfig {
    let mut cfg = AgentRuntimeConfig::production(RuntimePaths::from_dir(tmp.path().join("run")));
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: false,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.enable_auto_virtual_display_probe = false;
    cfg.gui_launch_spec = GuiLaunchSpec::disabled();
    cfg.ch0_keepalive_interval = Duration::from_secs(60);
    cfg.swapchain_alloc_mode = SwapchainAllocMode::MetadataOnly { slot_count: 2 };
    cfg.frame_consume_mode = FrameConsumeMode::Immediate;
    cfg.clipboard_backend = Some(Box::new(NullClipboard));
    cfg.audio_backend = Some(Box::new(NullAudio));
    cfg.tray_backend = Some(Box::new(NullTray));
    cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo {
        display_id: "phys_dp1".to_owned(),
        connector_name: "DP-1".to_owned(),
        display_name: "DP-1".to_owned(),
        native_width: 3840,
        native_height: 2160,
        logical_width: 3840,
        logical_height: 2160,
        stream_width: 3840,
        stream_height: 2160,
        refresh_hz: 60,
        origin_x: 0,
        origin_y: 0,
        rotation_clockwise_degree: 0,
        main_display: true,
        modes: vec![PhysicalDisplayMode {
            width: 3840,
            height: 2160,
            refresh_hz: 60,
        }],
    }]);
    cfg.shm_name = format!("pico-stage-c-{name}-{}", std::process::id());
    cfg
}

#[derive(Debug)]
pub(crate) struct InstantWaylandWaiter {
    pub(crate) origin_x: i32,
    pub(crate) origin_y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) refresh_hz: u32,
    pub(crate) fail: bool,
}

impl WaylandOutputReadinessWaiter for InstantWaylandWaiter {
    fn wait_for_output(
        &self,
        expected_name: &str,
        _timeout: Duration,
    ) -> Result<ReadyWaylandOutput, VirtualDisplayError> {
        if self.fail {
            return Err(VirtualDisplayError::WaylandReadiness(format!(
                "simulated Wayland readiness timeout for '{expected_name}'"
            )));
        }
        Ok(ReadyWaylandOutput {
            output_name: expected_name.to_owned(),
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            width: self.width,
            height: self.height,
            refresh_hz: self.refresh_hz,
        })
    }
}

pub(crate) struct IsolatedDbusDaemon {
    child: Child,
    pub(crate) address: String,
}

impl IsolatedDbusDaemon {
    pub(crate) fn start(dir: &Path) -> Option<Self> {
        let sock_path = dir.join("portal_vdisp_dbus.sock");
        let addr = format!("unix:path={}", sock_path.display());
        let cfg_path = dir.join("dbus.conf");
        let conf = format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{addr}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
    <allow send_type="method_call"/>
    <allow send_type="signal"/>
    <allow send_type="method_return"/>
    <allow send_type="error"/>
  </policy>
</busconfig>
"#
        );
        std::fs::write(&cfg_path, conf).ok()?;
        let child = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", cfg_path.display()))
            .arg("--nofork")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if sock_path.exists() {
                return Some(Self {
                    child,
                    address: addr,
                });
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for IsolatedDbusDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
