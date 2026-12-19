use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ash::vk;
use bytes::BytesMut;
use pico_agent::audio::{AudioError, AudioIoBackend};
use pico_agent::capabilities::PhysicalDisplayInfo;
use pico_agent::clipboard::{ClipboardBackend, ClipboardError};
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::desktop_capture::{CapturedDesktopFrame, CapturedFrameBacking, DesktopCaptureTier};
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::runtime::AgentRuntimeConfig;
use pico_agent::tray::{TrayBackend, TrayMenuSnapshot};
use pico_agent::wireless_stream::DesktopFrameProvider;
use pico_ipc::control::{HostCapabilities, VideoCodecCapability, VideoEncoderBackendKind};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::time::MonotonicNs;
use pico_protocol::ch0::{
    CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PDC, SWITCH_NAME_PICO_CONNECT,
    build_allocate_switch_channel_request, build_allocate_switch_channel_response,
    build_connect_peer_service_request, decode_allocate_switch_channel,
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

pub(crate) static M2B_GPU_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug)]
pub(crate) struct CountingAudioBackend {
    pub(crate) virtual_mic_pushes: Arc<AtomicUsize>,
}

impl AudioIoBackend for CountingAudioBackend {
    fn is_available(&self) -> bool {
        true
    }
    fn stop_streams(&mut self) {}
    fn push_virtual_mic_pcm(&mut self, _pcm: &[u8]) -> Result<(), AudioError> {
        self.virtual_mic_pushes.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(crate) struct NullAudioBackend;
impl AudioIoBackend for NullAudioBackend {
    fn is_available(&self) -> bool {
        false
    }
    fn stop_streams(&mut self) {}
}

#[derive(Debug, Default)]
pub(crate) struct NullClipboardBackend;
impl ClipboardBackend for NullClipboardBackend {
    fn is_available(&self) -> bool {
        false
    }
    fn read_candidates(&self) -> Result<Vec<RawClipboardCandidate>, ClipboardError> {
        Ok(Vec::new())
    }
    fn write_normalized(&self, _content: &NormalizedClipboard) -> Result<(), ClipboardError> {
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(crate) struct NullTrayBackend;
impl TrayBackend for NullTrayBackend {
    fn is_host_registered(&self) -> bool {
        false
    }
    fn update_menu(&mut self, _snapshot: &TrayMenuSnapshot) {}
}

pub(crate) struct SyntheticDesktopProvider {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) frame_seq: u32,
}

impl DesktopFrameProvider for SyntheticDesktopProvider {
    fn next_frame(&mut self, _timeout: Duration) -> Result<Option<CapturedDesktopFrame>, String> {
        std::thread::sleep(Duration::from_millis(16));
        let w = self.width;
        let h = self.height;
        let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
        let shift = (self.frame_seq % 8) * 16;
        for y in 0..h {
            for x in 0..w {
                let off = ((y as usize) * (w as usize) + (x as usize)) * 4;
                let (r, g, b) = if y < h / 2 && x < w / 2 {
                    (230u8, 40u8, (40u32 + shift).min(255) as u8)
                } else if y < h / 2 {
                    (40u8, 220u8, 50u8)
                } else if x < w / 2 {
                    (40u8, 70u8, 230u8)
                } else {
                    (230u8, 220u8, 40u8)
                };
                pixels[off] = r;
                pixels[off + 1] = g;
                pixels[off + 2] = b;
                pixels[off + 3] = 255;
            }
        }
        self.frame_seq = self.frame_seq.wrapping_add(1);
        Ok(Some(CapturedDesktopFrame {
            tier: DesktopCaptureTier::WlrScreencopy,
            width: w,
            height: h,
            timestamp_ns: MonotonicNs::now(),
            damage_rects: Vec::new(),
            backing: CapturedFrameBacking::CpuPixels {
                pixels,
                stride_bytes: w * 4,
                vk_format: vk::Format::R8G8B8A8_UNORM,
                swap_rb: false,
                flip_y: false,
            },
        }))
    }
}

pub(crate) struct MockHeadsetTcp {
    pub(crate) stream: TcpStream,
    pub(crate) rx_buf: BytesMut,
    pub(crate) ch0_seq: u32,
}

impl MockHeadsetTcp {
    pub(crate) async fn connect_and_authorize(addr: SocketAddr) -> Self {
        Self::connect_and_authorize_with_pdc(addr, 2).await
    }

    pub(crate) async fn connect_and_authorize_with_pdc(addr: SocketAddr, pdc_channel: u32) -> Self {
        let stream = TcpStream::connect(addr)
            .await
            .expect("模拟头显连接 pico-agent TCP 失败");
        let mut hmd = Self {
            stream,
            rx_buf: BytesMut::with_capacity(64 * 1024),
            ch0_seq: 1,
        };

        // 1) PRC1 前导帧
        let prc1 = Prc1Preamble::new([0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        hmd.stream.write_all(&prc1.encode_frame()).await.unwrap();

        // 2) Ch0 ConnectPeerServiceRequest
        let req = ConnectPeerServiceRequest {
            device_info: Some(DeviceInfo {
                device_id: "MOCK-HMD-SN-001".to_owned(),
                device_name: "swan".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "5.12.0".to_owned(),
            }),
            service_info: Some(ServiceInfo {
                service_id: "hmd_mock_001".to_owned(),
                service_name: "StreamingServiceAndroid".to_owned(),
                service_version: DEFAULT_SERVICE_VERSION.to_owned(),
                service_type: ServiceType::Default.as_i32(),
            }),
            connection_id: "m2b001".to_owned(),
            session_token: "mock-token-001".to_owned(),
        };
        let pkt = build_connect_peer_service_request(hmd.next_seq(), &req);
        hmd.send_raw(&pkt.encode_mux_frame().unwrap()).await;

        // 3) 等服务端 ConnectPeerServiceResponse + AllocateSwitchChannel("PICOConnect", 1)，并回复 + 声明 PDC=pdc_channel
        let mut got_connect_resp = false;
        let mut got_alloc_req = false;
        while !(got_connect_resp && got_alloc_req) {
            let f = hmd.recv_mux().await;
            if f.channel == CHANNEL_CH0 {
                match Ch0Packet::decode(&f.payload).unwrap() {
                    Ch0Packet::Response { .. } => got_connect_resp = true,
                    Ch0Packet::Request {
                        cmd: CMD_PROCESS_SERVICE_REQUEST,
                        seq,
                        payload,
                    } => {
                        let alloc = decode_allocate_switch_channel(&payload).unwrap();
                        assert_eq!(alloc.service_name, SWITCH_NAME_PICO_CONNECT);
                        let resp = build_allocate_switch_channel_response(seq);
                        hmd.send_raw(&resp.encode_mux_frame().unwrap()).await;
                        got_alloc_req = true;
                    }
                    _ => {}
                }
            }
        }
        // 头显声明 PDC=pdc_channel 并等待 Ch0 Response 确保服务端已登记完保留通道
        let pdc_seq = hmd.next_seq();
        let pdc_req = build_allocate_switch_channel_request(pdc_seq, SWITCH_NAME_PDC, pdc_channel);
        hmd.send_raw(&pdc_req.encode_mux_frame().unwrap()).await;

        // 4) 等待 ResetConnectPermissionEvent 与 PDC 登记响应
        let mut got_reset_perm = false;
        let mut got_pdc_ack = false;
        while !(got_reset_perm && got_pdc_ack) {
            let f = hmd.recv_mux().await;
            if f.channel == CHANNEL_CH0 {
                if let Ok(Ch0Packet::Response { seq, .. }) = Ch0Packet::decode(&f.payload)
                    && seq == pdc_seq
                {
                    got_pdc_ack = true;
                }
            } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT
                && matches!(
                    decode_ch1_event(&f.payload),
                    Ok(Ch1EventEnvelope::PreAuth(
                        PreAuthCh1Event::ResetConnectPermission(_)
                    ))
                )
            {
                got_reset_perm = true;
            }
        }

        // 5) ApplyConnectPermissionRequest -> ApplyConnectPermissionResponse
        hmd.send_ch1(&Ch1EventEnvelope::PreAuth(
            PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
                device_info: Some(DeviceInfo {
                    device_id: "MOCK-HMD-SN-001".to_owned(),
                    device_name: "swan".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "5.12.0".to_owned(),
                }),
                connection_type: ConnectionType::Tcp.as_i32(),
                token: String::new(),
            }),
        ))
        .await;
        match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(resp)) => {
                assert_eq!(resp.result.unwrap().result_code, 0);
            }
            other => panic!("期望 ApplyConnectPermissionResponse, 实际: {other:?}"),
        }

        // 6) ConnectToExternalDeviceRequest -> 访客免确认直接进入 Authorized
        hmd.send_ch1(&Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(
            Box::new(ConnectToExternalDeviceRequest {
                external_device_info: None,
                connection_type: ConnectionType::Tcp.as_i32(),
                local_address: "127.0.0.1".to_owned(),
                peer_address: "127.0.0.1".to_owned(),
                is_only_km_reverse_control: false,
                hmd_device_info: Some(DeviceInfo {
                    device_id: "MOCK-HMD-SN-001".to_owned(),
                    device_name: "swan".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "5.12.0".to_owned(),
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

        let mut got_connect_ok = false;
        let mut got_game_env = false;
        while !(got_connect_ok && got_game_env) {
            match hmd.recv_next_ch1().await {
                Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(resp)) => {
                    assert_eq!(resp.result.unwrap().result_code, 0);
                    got_connect_ok = true;
                }
                Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(_)) => {
                    got_game_env = true;
                }
                _ => {}
            }
        }
        hmd
    }

    pub(crate) fn next_seq(&mut self) -> u32 {
        let s = self.ch0_seq;
        self.ch0_seq += 1;
        s
    }

    pub(crate) async fn send_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
    }

    pub(crate) async fn send_ch1(&mut self, env: &Ch1EventEnvelope) {
        let frame = encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, env).unwrap();
        self.send_raw(&frame).await;
    }

    pub(crate) async fn recv_mux(&mut self) -> MuxFrame {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(frame) = try_decode_mux_frame(&mut self.rx_buf).unwrap() {
                    return frame;
                }
                let n = self.stream.read_buf(&mut self.rx_buf).await.unwrap();
                assert!(n > 0, "TCP 对端意外断开");
            }
        })
        .await
        .expect("等待 MuxFrame 超时")
    }

    pub(crate) async fn recv_next_ch1(&mut self) -> Ch1EventEnvelope {
        loop {
            let f = self.recv_mux().await;
            if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
                return decode_ch1_event(&f.payload).unwrap();
            }
        }
    }
}

pub(crate) fn build_isolated_agent_config(
    tmp: &tempfile::TempDir,
    shm_suffix: &str,
) -> AgentRuntimeConfig {
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("pico-rs"));
    let mut cfg = AgentRuntimeConfig::production(runtime_paths);
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        confirm_wireless_connect: false,
        auto_connect: false,
        auto_km_reverse_control: false,
        ..HostConnectPolicy::default()
    });
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.ch0_keepalive_interval = Duration::from_secs(60);
    cfg.gui_launch_spec = GuiLaunchSpec {
        program: PathBuf::from("/bin/true"),
        args: Vec::new(),
        env: Vec::new(),
    };
    cfg.swapchain_alloc_mode = SwapchainAllocMode::VulkanOrHeadless { slot_count: 3 };
    cfg.frame_consume_mode = FrameConsumeMode::DeferredAutoDrain;
    cfg.audio_backend = Some(Box::new(NullAudioBackend));
    cfg.clipboard_backend = Some(Box::new(NullClipboardBackend));
    cfg.tray_backend = Some(Box::new(NullTrayBackend));
    cfg.host_capabilities_override = Some(HostCapabilities {
        video_and_memory: pico_ipc::control::VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            vulkan_external_memory_dma_buf: true,
            vulkan_external_memory_opaque_fd: true,
            vulkan_external_semaphore_fd: true,
        },
        ..HostCapabilities::default()
    });
    cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo {
        display_id: "359063537".to_owned(),
        connector_name: "MOCK-1".to_owned(),
        display_name: "Mock Primary Display".to_owned(),
        native_width: 1920,
        native_height: 1080,
        logical_width: 1920,
        logical_height: 1080,
        stream_width: 1920,
        stream_height: 1080,
        refresh_hz: 60,
        origin_x: 0,
        origin_y: 0,
        rotation_clockwise_degree: 0,
        main_display: true,
        modes: Vec::new(),
    }]);
    cfg.shm_name = format!("pico-m2b-{shm_suffix}-{}", std::process::id());
    cfg
}
