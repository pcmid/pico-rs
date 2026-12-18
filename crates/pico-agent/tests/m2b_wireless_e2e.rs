//! M2-B 阶段 2 无线桌面出画、VR 双目出画、`"PUPB"` UDP 探针、90 Hz 追踪 → `PICOTRK2` →
//! `libopenxr_pico.so` → `pico-gui` 真实 GPU 端到端联合自测。
//!
//! 隔离红线：
//! - 全程使用 `tempfile::tempdir()` 独立运行目录与 `127.0.0.1:0` 临时端口；
//! - 绝不触碰宿主机活进程、`/run/user/1000/pico-rs`、`~/.config` 或宿主机物理显示模式；
//! - 零显卡型号硬编码、零合成器名称硬编码、零明文密钥或真实设备标识。

use std::ffi::{CStr, c_char};
use std::fs;
use std::mem::transmute;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::unix::io::AsFd as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use ash::vk;
use bytes::BytesMut;
use openxr_sys::Handle as _;
use openxr_sys::{
    ApplicationInfo, CURRENT_API_VERSION, CURRENT_LOADER_RUNTIME_VERSION, FormFactor, HandEXT,
    HandJointLocationEXT, HandJointLocationsEXT, HandJointsLocateInfoEXT, HandTrackerCreateInfoEXT,
    HandTrackerEXT, Instance, InstanceCreateFlags, InstanceCreateInfo, NegotiateLoaderInfo,
    NegotiateRuntimeRequest, Posef as XrPosef, Quaternionf, ReferenceSpaceCreateInfo,
    ReferenceSpaceType, Result as XrResult, Session, SessionBeginInfo, SessionCreateFlags,
    SessionCreateInfo, Space, SpaceLocation, SystemGetInfo, SystemId, Time, Vector3f, Version,
    View, ViewConfigurationType, ViewLocateInfo, ViewState, pfn,
};
use pico_agent::audio::{AUDIO_PCM_10MS_BYTES, AudioError, AudioIoBackend};
use pico_agent::capabilities::PhysicalDisplayInfo;
use pico_agent::clipboard::{ClipboardBackend, ClipboardError};
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::desktop_capture::{CapturedDesktopFrame, CapturedFrameBacking, DesktopCaptureTier};
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessOutputFormat, PreprocessSourceRect,
    PreprocessTextureViewDesc, PreprocessWarpConfig, forward_et_aadt_mesh_1d,
};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};
use pico_agent::tray::{TrayBackend, TrayMenuSnapshot};
use pico_agent::video_encoder::{
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VulkanVideoBackend,
};
use pico_agent::wireless_stream::{
    DesktopFrameProvider, VrEncodeScalingMode, VrStereoEncodeConfig,
};
use pico_ipc::control::{
    ActiveStreamingMode, ControlClientMessage, ControlHandshake, ControlServerMessage,
    DiagnosticFrame, DiagnosticLogLevel, HostCapabilities, VideoCodecCapability,
    VideoEncoderBackendKind, encode_control_frame, try_decode_control_frame,
};
use pico_ipc::render::{
    AcquireSwapchainImageRequest, BeginFrameRequest, CreateSessionRequest, CreateSwapchainRequest,
    EndFrameRequest, FrameSyncDesc, ProjectionLayerDesc, ProjectionViewDesc,
    ReleaseSwapchainImageRequest, RenderHandshakeRequest, RenderIpcClient, SwapchainSubImageRect,
    WaitFrameRequest, WaitSwapchainImageRequest,
};
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, RuntimePaths};
use pico_ipc::shm::TrackingShmReader;
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;
use pico_protocol::ch0::{
    CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PDC, SWITCH_NAME_PICO_CONNECT,
    build_allocate_switch_channel_request, build_allocate_switch_channel_response,
    build_connect_peer_service_request, decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::clipboard::{NormalizedClipboard, RawClipboardCandidate};
use pico_protocol::config::{HostConnectPolicy, VerificationMode};
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, MuxFrame, Prc1Preamble, encode_mux_frame_bytes,
    try_decode_mux_frame,
};
use pico_protocol::media::{
    ANNEX_B_START_CODE_4, PUPB_REQUEST_MTU_LEN, PUPB_REQUEST_SMALL_LEN, UdpProbeRequest,
    UdpProbeResponse, VIDEO_FRAME_HEADER_LEN, VideoFrameHeader, align_hevc_height_64,
    compute_desktop_bitrate_kbps, encode_idr_request_mux_frame, split_video_frame_payload,
};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ApplyConnectPermissionRequest, ChangeConfigEvent,
    ChangeDisplayStreamingParamRequest, CloseDisplayRequest, ConnectPeerServiceRequest,
    ConnectToExternalDeviceRequest, ConnectionType, ControlTrack, DEFAULT_APP_VERSION_CODE,
    DEFAULT_APP_VERSION_NAME, DEFAULT_SERVICE_VERSION, DEFAULT_SESSION_NAME, DeviceInfo,
    DisplayResolution, DisplayStreamingParam, LaunchSteamVrRequest, PicoConnectAppInfo,
    ServiceInfo, ServiceType, SessionActionType, SessionParam, SetDisplayResolutionRequest,
    SetStreamingSessionParamResponse, StartDisplayStreamingRequest, StartSteamVrStreamingRequest,
    StopDisplayStreamingRequest, TrackDirection, TransportParam, UdpProbeParam, VR_EYE_TRACK_LEFT,
    VR_EYE_TRACK_RIGHT, VideoCodecKind, VideoTrack,
};
use pico_protocol::tracking::{
    BinocularGazeData, DevicePoseEvent, EYE_COMBINED_TRACKED, EYE_STATUS_FULL_TRACKED, EyeFov,
    EyeGazeData2D, EyeTrackingDataEvent, EyeTrackingDataKhr, FacialSimulationDataEvent,
    FovChangedEvent,
    HAND_JOINT_COUNT, HandJoint, HandJointLocationsEvent, HandPosef, IpdChangedEvent,
    PICO_BLEND_SHAPE_COUNT, PICO_VISEME_COUNT, PicoBlendShapeIndex, SessionControlEvent,
    SingleHandData, SyncManagerStatsEvent, TrackedDevicePose, TrackedDeviceType,
    UpdateLocalSpaceHeightEvent, ViewLocationsEvent, WireQuatf, WireVec3f,
    encode_session_control_mux_frame,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket, UnixStream};
use tokio::sync::oneshot;

#[path = "common/bitstream_verifier.rs"]
mod bitstream_verifier;
#[path = "common/in_memory_vdisp.rs"]
mod in_memory_vdisp;
use bitstream_verifier::{LocalBitstreamVerifierSink, codec_ffmpeg_demuxer_name};

static M2B_GPU_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug)]
struct CountingAudioBackend {
    virtual_mic_pushes: Arc<AtomicUsize>,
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
struct NullAudioBackend;
impl AudioIoBackend for NullAudioBackend {
    fn is_available(&self) -> bool {
        false
    }
    fn stop_streams(&mut self) {}
}

#[derive(Debug, Default)]
struct NullClipboardBackend;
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
struct NullTrayBackend;
impl TrayBackend for NullTrayBackend {
    fn is_host_registered(&self) -> bool {
        false
    }
    fn update_menu(&mut self, _snapshot: &TrayMenuSnapshot) {}
}

struct SyntheticDesktopProvider {
    width: u32,
    height: u32,
    frame_seq: u32,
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

struct MockHeadsetTcp {
    stream: TcpStream,
    rx_buf: BytesMut,
    ch0_seq: u32,
}

impl MockHeadsetTcp {
    async fn connect_and_authorize(addr: SocketAddr) -> Self {
        Self::connect_and_authorize_with_pdc(addr, 2).await
    }

    async fn connect_and_authorize_with_pdc(addr: SocketAddr, pdc_channel: u32) -> Self {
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

    fn next_seq(&mut self) -> u32 {
        let s = self.ch0_seq;
        self.ch0_seq += 1;
        s
    }

    async fn send_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
    }

    async fn send_ch1(&mut self, env: &Ch1EventEnvelope) {
        let frame = encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, env).unwrap();
        self.send_raw(&frame).await;
    }

    async fn recv_mux(&mut self) -> MuxFrame {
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

    async fn recv_next_ch1(&mut self) -> Ch1EventEnvelope {
        loop {
            let f = self.recv_mux().await;
            if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
                return decode_ch1_event(&f.payload).unwrap();
            }
        }
    }
}

fn build_isolated_agent_config(tmp: &tempfile::TempDir, shm_suffix: &str) -> AgentRuntimeConfig {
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

/// 校验剥离 60B 包头后的 HEVC/H.264 Annex-B 码流可被外部 `ffprobe` + `ffmpeg -v error -xerror` 完整解码。
fn verify_bitstream_with_ffprobe_and_ffmpeg(
    bitstream: &[u8],
    demuxer: &str,
    expected_codec: &str,
    expected_width: u32,
    expected_height: u32,
    expected_min_frames: usize,
) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join(format!("stream.{demuxer}"));
    fs::write(&file_path, bitstream).unwrap();

    // 1) ffprobe 校验编解码器、宽高
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-f",
            demuxer,
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height",
            "-of",
            "csv=p=0",
        ])
        .arg(&file_path)
        .output()
        .expect("执行 ffprobe 失败");
    assert!(
        probe.status.success(),
        "ffprobe 失败: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let stdout = String::from_utf8_lossy(&probe.stdout).trim().to_owned();
    let expected_csv = format!("{expected_codec},{expected_width},{expected_height}");
    assert_eq!(
        stdout, expected_csv,
        "ffprobe 解析流规格与预期不一致: actual={stdout:?}, expected={expected_csv:?}"
    );

    // 2) ffmpeg 严格零错误全帧解码为 rawvideo，统计解码帧数
    let decode = Command::new("ffmpeg")
        .args(["-v", "error", "-xerror", "-f", demuxer, "-i"])
        .arg(&file_path)
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("执行 ffmpeg 失败");
    assert!(
        decode.status.success(),
        "ffmpeg 严格解码失败: {}",
        String::from_utf8_lossy(&decode.stderr)
    );
    assert!(
        decode.stderr.is_empty(),
        "ffmpeg 输出非空 stderr: {}",
        String::from_utf8_lossy(&decode.stderr)
    );
    let frame_bytes = (expected_width as usize) * (expected_height as usize) * 3;
    let decoded_frames = decode.stdout.len() / frame_bytes;
    assert!(
        decoded_frames >= expected_min_frames,
        "ffmpeg 实解帧数不足: got={decoded_frames}, expected>={expected_min_frames}"
    );
    decode.stdout[..frame_bytes].to_vec()
}

fn assert_quadrant_and_bottom_padding(
    rgb24: &[u8],
    coded_w: u32,
    coded_h: u32,
    visible_h: u32,
    label: &str,
) {
    let px = |x: u32, y: u32| -> (u8, u8, u8) {
        let off = ((y as usize) * (coded_w as usize) + (x as usize)) * 3;
        (rgb24[off], rgb24[off + 1], rgb24[off + 2])
    };
    let tl = px(coded_w / 4, visible_h / 4);
    let tr = px(coded_w * 3 / 4, visible_h / 4);
    let bl = px(coded_w / 4, visible_h * 3 / 4);
    let br = px(coded_w * 3 / 4, visible_h * 3 / 4);
    assert!(tl.0 > 160 && tl.1 < 90, "[{label}] 左上红象限异常: {tl:?}");
    assert!(tr.1 > 160 && tr.0 < 90, "[{label}] 右上绿象限异常: {tr:?}");
    assert!(bl.2 > 160 && bl.0 < 90, "[{label}] 左下蓝象限异常: {bl:?}");
    assert!(
        br.0 > 160 && br.1 > 160 && br.2 < 90,
        "[{label}] 右下黄象限异常: {br:?}"
    );
    if coded_h > visible_h {
        let pad_y = visible_h + (coded_h - visible_h) / 2;
        let pad = px(coded_w / 2, pad_y);
        assert!(
            pad.0 < 24 && pad.1 < 24 && pad.2 < 24,
            "[{label}] 底部 64px 对齐填充行应为纯黑 (y={pad_y}): {pad:?}"
        );
    }
}

fn contains_hevc_idr_nal(bitstream: &[u8]) -> bool {
    bitstream.windows(6).any(|w| {
        if w[0..4] != ANNEX_B_START_CODE_4 {
            return false;
        }
        let nal_type = (w[4] >> 1) & 0x3F;
        nal_type == 19 || nal_type == 20
    })
}

fn contains_h264_idr_nal(bitstream: &[u8]) -> bool {
    bitstream.windows(5).any(|w| {
        if w[0..4] != ANNEX_B_START_CODE_4 {
            return false;
        }
        let nal_type = w[4] & 0x1F;
        nal_type == 5
    })
}

fn probe_bitstream_r_frame_rate(bitstream: &[u8], demuxer: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join(format!("stream_fps.{demuxer}"));
    fs::write(&file_path, bitstream).unwrap();
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-f",
            demuxer,
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=r_frame_rate",
            "-of",
            "csv=p=0",
        ])
        .arg(&file_path)
        .output()
        .expect("执行 ffprobe 查询帧率失败");
    assert!(
        probe.status.success(),
        "ffprobe 查询帧率失败: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    String::from_utf8_lossy(&probe.stdout).trim().to_owned()
}

/// 经 `ffmpeg -bsf:v trace_headers` 直接从 Annex-B SPS VUI 核验 `num_units_in_tick` 与 `time_scale` 精确数值。
fn assert_sps_vui_timing_matches(bitstream: &[u8], profile: VideoCodecProfile, expected_fps: u32) {
    let demuxer = codec_ffmpeg_demuxer_name(profile);
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join(format!("stream_vui.{demuxer}"));
    fs::write(&file_path, bitstream).unwrap();
    let out = Command::new("ffmpeg")
        .args(["-v", "info", "-f", demuxer, "-i"])
        .arg(&file_path)
        .args(["-c", "copy", "-bsf:v", "trace_headers", "-f", "null", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("执行 ffmpeg trace_headers 失败");
    assert!(
        out.status.success(),
        "ffmpeg trace_headers 失败: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let trace = String::from_utf8_lossy(&out.stderr);
    let (units_key, scale_key, expected_scale) = match profile {
        VideoCodecProfile::H264 => ("num_units_in_tick", "time_scale", expected_fps * 2),
        VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
            ("vui_num_units_in_tick", "vui_time_scale", expected_fps)
        }
    };
    let extract_val = |key: &str| -> Option<u32> {
        trace.lines().find_map(|line| {
            let after_key = line.split(key).nth(1)?;
            let eq = after_key.split('=').nth(1)?.trim();
            eq.parse::<u32>().ok()
        })
    };
    assert_eq!(
        extract_val(units_key),
        Some(1),
        "{profile:?} SPS VUI {units_key} 必须为 1"
    );
    assert_eq!(
        extract_val(scale_key),
        Some(expected_scale),
        "{profile:?} SPS VUI {scale_key} 必须为 {expected_scale} (fps={expected_fps})"
    );
}

fn infer_target_dir_from_exe(exe: &Path) -> Option<PathBuf> {
    for anc in exe.ancestors() {
        if anc
            .file_name()
            .is_some_and(|n| n == "debug" || n == "release")
        {
            return anc.parent().map(Path::to_path_buf);
        }
    }
    None
}

fn locate_or_build_cdylib() -> PathBuf {
    let exe = std::env::current_exe().expect("无法获取当前测试可执行文件路径");
    let find_existing = || -> Vec<(SystemTime, PathBuf)> {
        let mut out = Vec::new();
        let mut roots: Vec<PathBuf> = exe.ancestors().skip(1).map(Path::to_path_buf).collect();
        if let Some(tdir) = infer_target_dir_from_exe(&exe) {
            roots.push(tdir.join("debug"));
            roots.push(tdir.join("release"));
        }
        for root in roots {
            let direct = root.join("libopenxr_pico.so");
            if direct.is_file()
                && let Ok(meta) = fs::metadata(&direct)
                && let Ok(mt) = meta.modified()
            {
                out.push((mt, direct));
            }
        }
        out
    };
    let mut found = find_existing();
    if found.is_empty() {
        let target_dir = infer_target_dir_from_exe(&exe)
            .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../..")
                    .join("target")
            });
        let status = Command::new("cargo")
            .args(["build", "-p", "pico-openxr", "--lib"])
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .expect("构建 libopenxr_pico.so 失败");
        assert!(status.success(), "构建 libopenxr_pico.so 返回非零");
        found = find_existing();
    }
    found.sort_by_key(|a| std::cmp::Reverse(a.0));
    found
        .into_iter()
        .next()
        .expect("未找到 libopenxr_pico.so")
        .1
}

fn fixed_cstr<const N: usize>(s: &str) -> [c_char; N] {
    let mut buf = [0 as c_char; N];
    for (i, b) in s.bytes().take(N.saturating_sub(1)).enumerate() {
        buf[i] = b as c_char;
    }
    buf
}

fn identity_xr_pose() -> XrPosef {
    XrPosef {
        orientation: Quaternionf {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        position: Vector3f {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    }
}

async fn write_gui_frame<T: serde::Serialize>(stream: &mut UnixStream, msg: &T) {
    let bytes = encode_control_frame(msg).unwrap();
    stream.write_all(&bytes).await.unwrap();
    stream.flush().await.unwrap();
}

async fn read_gui_frame(stream: &mut UnixStream, buf: &mut BytesMut) -> ControlServerMessage {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(msg) = try_decode_control_frame::<ControlServerMessage>(buf).unwrap() {
                return msg;
            }
            let n = stream.read_buf(buf).await.unwrap();
            assert!(n > 0, "gui.sock 对端断开");
        }
    })
    .await
    .expect("等待 gui.sock 消息超时")
}

// =============================================================================
// 测试 1：真实 GPU 无线桌面出画、64px 高度对齐、无损切分辨率、0xbd 0x01 按需 IDR 与 ffprobe/ffmpeg 实解
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_real_gpu_wireless_desktop_streaming_resize_idr_and_ffprobe_e2e() {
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
    let mut cfg = build_isolated_agent_config(&tmp, "desktop");
    cfg.desktop_frame_provider_factory = Some(Arc::new(|_ctx, w, h| {
        Ok(Box::new(SyntheticDesktopProvider {
            width: w,
            height: h,
            frame_seq: 0,
        }))
    }));
    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;

    // 1) 请求桌面起流 1280x720@60 -> HEVC 64px 高度对齐应协商为 1280x768
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "desk-001".to_owned(),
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
                capture_resolution: Some(DisplayResolution {
                    width: 1280.0,
                    height: 720.0,
                    scale: 1.0,
                }),
            }],
        }),
    ))
    .await;

    let session_req = match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => *r,
        other => panic!("期望 SetStreamingSessionParamRequest, 实际: {other:?}"),
    };
    assert_eq!(session_req.action_type, SessionActionType::Desktop.as_i32());
    assert!(!session_req.config_json.is_empty());
    assert!(!session_req.audio_config_json.is_empty());
    let sp = session_req.session_param.as_ref().unwrap();
    assert_eq!(sp.video_tracks.len(), 1);
    let vt = &sp.video_tracks[0];
    assert_eq!(vt.src_width, 1280);
    assert_eq!(vt.src_height, 720);
    assert_eq!(vt.display_width, 1280);
    assert_eq!(vt.display_height, 720);
    let vc = vt.codec_param.as_ref().unwrap();
    assert_eq!(vc.coded_width, 1280);
    assert_eq!(vc.coded_height, align_hevc_height_64(720));
    assert_eq!(vc.coded_height, 768);
    let pc_udp_probe = sp.udp_probe.as_ref().unwrap();
    assert!(pc_udp_probe.port > 0);

    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(r)) => {
            assert_eq!(r.result.unwrap().result_code, 0);
            assert_eq!(
                r.streaming_params[0]
                    .capture_resolution
                    .as_ref()
                    .unwrap()
                    .scale,
                0.0
            );
        }
        other => panic!("期望 StartDisplayStreamingResponse, 实际: {other:?}"),
    }

    // 2) 头显回复 SetStreamingSessionParamResponse（绑定视频下行 ch=5、控制 ch=6）
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: session_req.request_id.clone(),
                action_type: SessionActionType::Desktop.as_i32(),
                session_param: Some(SessionParam {
                    session_id: sp.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: Vec::new(),
                    video_tracks: vec![VideoTrack {
                        track_id: vt.track_id.clone(),
                        display_or_eye_name: "359063537".to_owned(),
                        codec_param: vt.codec_param.clone(),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 5,
                        }),
                        framing: vt.framing.clone(),
                        src_width: 1280,
                        src_height: 720,
                        display_width: 1280,
                        display_height: 720,
                    }],
                    control_track: Some(ControlTrack {
                        track_id: sp.control_track.as_ref().unwrap().track_id.clone(),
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

    // 3) 接收前 4 帧（0=IDR, 1..3=P 帧）后发 0xbd 0x01 按需 IDR
    let mut seg1_hevc = Vec::<u8>::new();
    let mut seg1_frames = 0usize;
    let mut last_fidx_before_idr = 0u32;
    let mut idr_requested = false;
    let mut saw_on_demand_idr = false;

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !saw_on_demand_idr {
        let f = hmd.recv_mux().await;
        if f.channel != 0x05 {
            continue;
        }
        assert!(f.payload.len() > VIDEO_FRAME_HEADER_LEN);
        let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
        assert_eq!(hdr.pose_quat_xyzw, [0.0; 4]);
        assert_eq!(hdr.pose_pos_xyz, [0.0; 3]);
        assert_eq!(hdr.foveation_uv, [0.0; 2]);
        assert_eq!(hdr.render_duration_ms, 0);
        assert!(hdr.timestamp_ns > 0);
        assert_eq!(&bs[0..4], &ANNEX_B_START_CODE_4);

        let is_idr = contains_hevc_idr_nal(bs);
        if seg1_frames == 0 {
            assert_eq!(hdr.frame_index, 0);
            assert!(is_idr, "桌面首帧必须为 HEVC IDR 关键帧");
        } else if !idr_requested {
            assert_eq!(hdr.frame_index, seg1_frames as u32);
            assert!(!is_idr, "无限 GOP 稳态期间不应自发插入周期 IDR");
        } else if is_idr {
            // S09 实证：0xbd 0x01 按需 IDR 绝对不归零 frame_index！
            assert!(
                hdr.frame_index > last_fidx_before_idr,
                "按需 IDR 不得归零 frame_index: got={}, prev={last_fidx_before_idr}",
                hdr.frame_index
            );
            saw_on_demand_idr = true;
        }

        seg1_hevc.extend_from_slice(bs);
        seg1_frames += 1;

        if seg1_frames == 4 && !idr_requested {
            last_fidx_before_idr = hdr.frame_index;
            idr_requested = true;
            let idr_mux = encode_idr_request_mux_frame(0x05).unwrap();
            hmd.send_raw(&idr_mux).await;
        }
    }
    assert!(
        saw_on_demand_idr,
        "发出 0xbd 0x01 后必须收到按需 IDR 关键帧"
    );

    let seg1_rgb = verify_bitstream_with_ffprobe_and_ffmpeg(
        &seg1_hevc,
        "hevc",
        "hevc",
        1280,
        768,
        seg1_frames,
    );
    assert_quadrant_and_bottom_padding(&seg1_rgb, 1280, 768, 720, "desktop-1280x720->768");

    // 4) 发送 SetDisplayResolutionRequest 切至 640x360 -> 对齐编码为 640x384 且 frame_index 归零重发 IDR
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "resize-001".to_owned(),
            display_id: "359063537".to_owned(),
            resolution: Some(DisplayResolution {
                width: 640.0,
                height: 360.0,
                scale: 1.0,
            }),
        }),
    ))
    .await;

    let mut seg2_hevc = Vec::<u8>::new();
    let mut seg2_frames = 0usize;
    let mut started_seg2 = false;
    let mut got_resize_resp = false;
    let resize_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < resize_deadline && !(got_resize_resp && seg2_frames >= 3) {
        let f = hmd.recv_mux().await;
        if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            if let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(r))) =
                decode_ch1_event(&f.payload)
            {
                assert_eq!(r.result.unwrap().result_code, 0);
                got_resize_resp = true;
            }
            continue;
        }
        if f.channel != 0x05 {
            continue;
        }
        let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
        if !started_seg2 {
            if hdr.frame_index == 0 && contains_hevc_idr_nal(bs) {
                started_seg2 = true;
                seg2_hevc.extend_from_slice(bs);
                seg2_frames = 1;
            }
        } else {
            assert_eq!(hdr.frame_index, seg2_frames as u32);
            seg2_hevc.extend_from_slice(bs);
            seg2_frames += 1;
        }
    }
    assert!(got_resize_resp, "应收到 SetDisplayResolutionResponse");
    assert!(
        started_seg2 && seg2_frames >= 3,
        "切分辨率后应收到 frame_index=0 新分辨率 HEVC 流"
    );
    let seg2_rgb =
        verify_bitstream_with_ffprobe_and_ffmpeg(&seg2_hevc, "hevc", "hevc", 640, 384, seg2_frames);
    assert_quadrant_and_bottom_padding(&seg2_rgb, 640, 384, 360, "desktop-640x360->384");

    // 5) 停流校验过渡态 SetStreamingSessionParamRequest(action_type=0)
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StopDisplayStreamingRequest(StopDisplayStreamingRequest {
            request_id: "stop-001".to_owned(),
            reason_or_flag: 1,
            display_id: "359063537".to_owned(),
        }),
    ))
    .await;
    let mut got_transition = false;
    let mut got_stop_resp = false;
    while !(got_transition && got_stop_resp) {
        match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
                assert_eq!(r.action_type, SessionActionType::Transition.as_i32());
                assert!(r.session_param.unwrap().video_tracks.is_empty());
                got_transition = true;
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::StopDisplayStreamingResponse(r)) => {
                assert_eq!(r.result.unwrap().result_code, 0);
                got_stop_resp = true;
            }
            _ => {}
        }
    }

    agent.shutdown().await;
}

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
    let cdylib_path = locate_or_build_cdylib();
    let oxr_rt_dir = runtime_dir.clone();
    tokio::task::spawn_blocking(move || {
        let prev_rt = std::env::var_os(ENV_RUNTIME_DIR);
        let prev_sock = std::env::var_os("PICO_OPENXR_SOCKET");
        unsafe {
            std::env::remove_var("PICO_OPENXR_SOCKET");
            std::env::set_var(ENV_RUNTIME_DIR, &oxr_rt_dir);
        }

        let lib = unsafe { libloading::Library::new(&cdylib_path) }.unwrap();
        let negotiate: libloading::Symbol<'_, pfn::NegotiateLoaderRuntimeInterface> =
            unsafe { lib.get(b"xrNegotiateLoaderRuntimeInterface\0") }.unwrap();

        let loader_info = NegotiateLoaderInfo {
            struct_type: NegotiateLoaderInfo::TYPE,
            struct_version: NegotiateLoaderInfo::VERSION,
            struct_size: std::mem::size_of::<NegotiateLoaderInfo>(),
            min_interface_version: 1,
            max_interface_version: CURRENT_LOADER_RUNTIME_VERSION as u32,
            min_api_version: Version::new(1, 0, 0),
            max_api_version: CURRENT_API_VERSION,
        };
        let mut runtime_req = NegotiateRuntimeRequest {
            struct_type: NegotiateRuntimeRequest::TYPE,
            struct_version: NegotiateRuntimeRequest::VERSION,
            struct_size: std::mem::size_of::<NegotiateRuntimeRequest>(),
            runtime_interface_version: 0,
            runtime_api_version: Version::from_raw(0),
            get_instance_proc_addr: None,
        };
        assert_eq!(
            unsafe { negotiate(&raw const loader_info, &raw mut runtime_req) },
            XrResult::SUCCESS
        );
        let gipa = runtime_req.get_instance_proc_addr.unwrap();

        macro_rules! load_pfn {
            ($inst:expr, $name:literal, $ty:ty) => {{
                let mut fn_ptr: Option<pfn::VoidFunction> = None;
                let cname = CStr::from_bytes_with_nul(concat!($name, "\0").as_bytes()).unwrap();
                let rc = unsafe { gipa($inst, cname.as_ptr(), &raw mut fn_ptr) };
                assert_eq!(rc, XrResult::SUCCESS, "加载 {} 失败", $name);
                unsafe { transmute::<pfn::VoidFunction, $ty>(fn_ptr.unwrap()) }
            }};
        }

        let xr_create_instance = load_pfn!(Instance::NULL, "xrCreateInstance", pfn::CreateInstance);
        let ext_names = [
            c"XR_MND_headless".as_ptr(),
            c"XR_EXT_hand_tracking".as_ptr(),
        ];
        let inst_ci = InstanceCreateInfo {
            ty: InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: InstanceCreateFlags::EMPTY,
            application_info: ApplicationInfo {
                application_name: fixed_cstr("m2b-oxr-e2e"),
                application_version: 1,
                engine_name: fixed_cstr("pico-rs"),
                engine_version: 1,
                api_version: Version::new(1, 0, 34),
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: ext_names.len() as u32,
            enabled_extension_names: ext_names.as_ptr(),
        };
        let mut inst = Instance::NULL;
        assert_eq!(
            unsafe { xr_create_instance(&raw const inst_ci, &raw mut inst) },
            XrResult::SUCCESS
        );

        let xr_get_system = load_pfn!(inst, "xrGetSystem", pfn::GetSystem);
        let xr_create_session = load_pfn!(inst, "xrCreateSession", pfn::CreateSession);
        let xr_begin_session = load_pfn!(inst, "xrBeginSession", pfn::BeginSession);
        let xr_create_ref_space =
            load_pfn!(inst, "xrCreateReferenceSpace", pfn::CreateReferenceSpace);
        let xr_locate_space = load_pfn!(inst, "xrLocateSpace", pfn::LocateSpace);
        let xr_locate_views = load_pfn!(inst, "xrLocateViews", pfn::LocateViews);
        let xr_create_hand_tracker =
            load_pfn!(inst, "xrCreateHandTrackerEXT", pfn::CreateHandTrackerEXT);
        let xr_locate_hand_joints =
            load_pfn!(inst, "xrLocateHandJointsEXT", pfn::LocateHandJointsEXT);
        let xr_destroy_instance = load_pfn!(inst, "xrDestroyInstance", pfn::DestroyInstance);

        let mut sys_id = SystemId::NULL;
        let sys_info = SystemGetInfo {
            ty: SystemGetInfo::TYPE,
            next: ptr::null(),
            form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
        };
        assert_eq!(
            unsafe { xr_get_system(inst, &raw const sys_info, &raw mut sys_id) },
            XrResult::SUCCESS
        );

        let sess_ci = SessionCreateInfo {
            ty: SessionCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: SessionCreateFlags::EMPTY,
            system_id: sys_id,
        };
        let mut sess = Session::NULL;
        assert_eq!(
            unsafe { xr_create_session(inst, &raw const sess_ci, &raw mut sess) },
            XrResult::SUCCESS
        );
        let begin_info = SessionBeginInfo {
            ty: SessionBeginInfo::TYPE,
            next: ptr::null(),
            primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
        };
        assert_eq!(
            unsafe { xr_begin_session(sess, &raw const begin_info) },
            XrResult::SUCCESS
        );

        let mut local_space = Space::NULL;
        let mut stage_space = Space::NULL;
        let mut view_space = Space::NULL;
        assert_eq!(
            unsafe {
                xr_create_ref_space(
                    sess,
                    &ReferenceSpaceCreateInfo {
                        ty: ReferenceSpaceCreateInfo::TYPE,
                        next: ptr::null(),
                        reference_space_type: ReferenceSpaceType::LOCAL,
                        pose_in_reference_space: identity_xr_pose(),
                    },
                    &raw mut local_space,
                )
            },
            XrResult::SUCCESS
        );
        assert_eq!(
            unsafe {
                xr_create_ref_space(
                    sess,
                    &ReferenceSpaceCreateInfo {
                        ty: ReferenceSpaceCreateInfo::TYPE,
                        next: ptr::null(),
                        reference_space_type: ReferenceSpaceType::STAGE,
                        pose_in_reference_space: identity_xr_pose(),
                    },
                    &raw mut stage_space,
                )
            },
            XrResult::SUCCESS
        );
        assert_eq!(
            unsafe {
                xr_create_ref_space(
                    sess,
                    &ReferenceSpaceCreateInfo {
                        ty: ReferenceSpaceCreateInfo::TYPE,
                        next: ptr::null(),
                        reference_space_type: ReferenceSpaceType::VIEW,
                        pose_in_reference_space: identity_xr_pose(),
                    },
                    &raw mut view_space,
                )
            },
            XrResult::SUCCESS
        );

        let query_time = Time::from_nanos(MonotonicNs::now().as_ns());

        // M2：LOCAL 参考空间原点位于 (0, +local_floor_height, 0)，STAGE 参考空间原点位于地面 (0, 0, 0)
        let mut loc = SpaceLocation {
            ty: SpaceLocation::TYPE,
            next: ptr::null_mut(),
            location_flags: openxr_sys::SpaceLocationFlags::EMPTY,
            pose: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { xr_locate_space(view_space, local_space, query_time, &raw mut loc) },
            XrResult::SUCCESS
        );
        assert!((loc.pose.position.x - hmd_pos[0]).abs() < 1e-4);
        assert!((loc.pose.position.y - (hmd_pos[1] - local_floor_height)).abs() < 1e-4);
        assert!((loc.pose.position.z - hmd_pos[2]).abs() < 1e-4);

        let mut stage_loc = SpaceLocation {
            ty: SpaceLocation::TYPE,
            next: ptr::null_mut(),
            location_flags: openxr_sys::SpaceLocationFlags::EMPTY,
            pose: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { xr_locate_space(view_space, stage_space, query_time, &raw mut stage_loc) },
            XrResult::SUCCESS
        );
        assert!((stage_loc.pose.position.x - hmd_pos[0]).abs() < 1e-4);
        assert!((stage_loc.pose.position.y - hmd_pos[1]).abs() < 1e-4);
        assert!((stage_loc.pose.position.z - hmd_pos[2]).abs() < 1e-4);

        // 校验 xrLocateViews：精确返回 FovChangedEvent 原生 OpenXR 弧度（零二次 atan 失真）与 ViewLocationsEvent 逐眼位姿
        let mut view_state = ViewState {
            ty: ViewState::TYPE,
            next: ptr::null_mut(),
            view_state_flags: openxr_sys::ViewStateFlags::EMPTY,
        };
        let mut views = [
            View {
                ty: View::TYPE,
                next: ptr::null_mut(),
                pose: identity_xr_pose(),
                fov: openxr_sys::Fovf::default(),
            },
            View {
                ty: View::TYPE,
                next: ptr::null_mut(),
                pose: identity_xr_pose(),
                fov: openxr_sys::Fovf::default(),
            },
        ];
        let mut count_out = 0u32;
        assert_eq!(
            unsafe {
                xr_locate_views(
                    sess,
                    &ViewLocateInfo {
                        ty: ViewLocateInfo::TYPE,
                        next: ptr::null(),
                        view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
                        display_time: query_time,
                        space: local_space,
                    },
                    &raw mut view_state,
                    2,
                    &raw mut count_out,
                    views.as_mut_ptr(),
                )
            },
            XrResult::SUCCESS
        );
        assert_eq!(count_out, 2);
        assert!((views[0].fov.angle_left - fov_rad_l[0]).abs() < 1e-5);
        assert!((views[0].fov.angle_right - fov_rad_l[1]).abs() < 1e-5);
        assert!((views[0].fov.angle_up - fov_rad_l[2]).abs() < 1e-5);
        assert!((views[0].fov.angle_down - fov_rad_l[3]).abs() < 1e-5);
        assert!((views[1].fov.angle_left - fov_rad_r[0]).abs() < 1e-5);
        assert!((views[1].fov.angle_right - fov_rad_r[1]).abs() < 1e-5);
        assert!((views[1].fov.angle_up - fov_rad_r[2]).abs() < 1e-5);
        assert!((views[1].fov.angle_down - fov_rad_r[3]).abs() < 1e-5);
        assert!((views[0].pose.position.x - (hmd_pos[0] - 0.031_45)).abs() < 1e-4);
        assert!((views[1].pose.position.x - (hmd_pos[0] + 0.031_45)).abs() < 1e-4);
        assert!(
            (views[0].pose.position.y - (hmd_pos[1] - local_floor_height + 0.002)).abs() < 1e-4
        );
        assert!((views[0].pose.position.z - (hmd_pos[2] - 0.015)).abs() < 1e-4);

        // 校验 26 关节左手（验证 HandPosef 反向字段解析准确无误）
        let mut hand_tracker = HandTrackerEXT::NULL;
        assert_eq!(
            unsafe {
                xr_create_hand_tracker(
                    sess,
                    &HandTrackerCreateInfoEXT {
                        ty: HandTrackerCreateInfoEXT::TYPE,
                        next: ptr::null(),
                        hand: HandEXT::LEFT,
                        hand_joint_set: openxr_sys::HandJointSetEXT::DEFAULT,
                    },
                    &raw mut hand_tracker,
                )
            },
            XrResult::SUCCESS
        );
        let mut joint_locs = [HandJointLocationEXT {
            location_flags: openxr_sys::SpaceLocationFlags::EMPTY,
            pose: identity_xr_pose(),
            radius: 0.0,
        }; HAND_JOINT_COUNT];
        let mut hand_out = HandJointLocationsEXT {
            ty: HandJointLocationsEXT::TYPE,
            next: ptr::null_mut(),
            is_active: openxr_sys::Bool32::from_raw(0),
            joint_count: HAND_JOINT_COUNT as u32,
            joint_locations: joint_locs.as_mut_ptr(),
        };
        assert_eq!(
            unsafe {
                xr_locate_hand_joints(
                    hand_tracker,
                    &HandJointsLocateInfoEXT {
                        ty: HandJointsLocateInfoEXT::TYPE,
                        next: ptr::null(),
                        base_space: local_space,
                        time: query_time,
                    },
                    &raw mut hand_out,
                )
            },
            XrResult::SUCCESS
        );
        assert_eq!(hand_out.is_active.into_raw(), 1);
        assert!((joint_locs[0].pose.position.x - (-0.20)).abs() < 1e-4);
        assert!((joint_locs[25].pose.position.x - (-0.20 + 25.0 * 0.005)).abs() < 1e-4);

        assert_eq!(unsafe { xr_destroy_instance(inst) }, XrResult::SUCCESS);

        unsafe {
            match prev_rt {
                Some(v) => std::env::set_var(ENV_RUNTIME_DIR, v),
                None => std::env::remove_var(ENV_RUNTIME_DIR),
            }
            match prev_sock {
                Some(v) => std::env::set_var("PICO_OPENXR_SOCKET", v),
                None => std::env::remove_var("PICO_OPENXR_SOCKET"),
            }
        }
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

// =============================================================================
// 测试 4 [P0 回归]：头显麦克风上行通道 (AudioTrack[1] Recv, 默认 Ch 0x03) 绝不写入宿主机扬声器播放后端
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_p0_headset_mic_inbound_never_plays_on_host_speaker_in_desktop_and_vr() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = build_isolated_agent_config(&tmp, "p0-mic-isolation");
    let virtual_mic_pushes = Arc::new(AtomicUsize::new(0));
    cfg.audio_backend = Some(Box::new(CountingAudioBackend {
        virtual_mic_pushes: Arc::clone(&virtual_mic_pushes),
    }));
    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;

    let query_audio_stats = |tx: &tokio::sync::mpsc::Sender<RuntimeControlCommand>| {
        let tx = tx.clone();
        async move {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(RuntimeControlCommand::QueryAudioBridgeStats(reply_tx))
                .await
                .unwrap();
            reply_rx.await.unwrap()
        }
    };

    let pcm_10ms = vec![0x3Au8; AUDIO_PCM_10MS_BYTES];

    // 1) 阶段 2 桌面起流：核验 AudioTrack[0]=Send ch=2, AudioTrack[1]=Recv ch=3
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "p0-desk-1".to_owned(),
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

    let desk_session_req = match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => *r,
        other => panic!("期望 SetStreamingSessionParamRequest, 实际: {other:?}"),
    };
    let _ = hmd.recv_next_ch1().await; // StartDisplayStreamingResponse
    let desk_sp = desk_session_req.session_param.as_ref().unwrap();
    assert_eq!(desk_sp.audio_tracks.len(), 2);
    assert_eq!(
        desk_sp.audio_tracks[0]
            .transport
            .as_ref()
            .unwrap()
            .channel_id,
        2
    );
    let mic_recv_ch = desk_sp.audio_tracks[1]
        .transport
        .as_ref()
        .unwrap()
        .channel_id as u8;
    assert_eq!(mic_recv_ch, 3);

    // 1a) Desktop + AudioOutputMode::Both + audio_mic_enabled = true
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: r#"{"audio":{"output":"both","mic":true}}"#.to_owned(),
        },
    )))
    .await;
    hmd.send_raw(&encode_mux_frame_bytes(mic_recv_ch, &pcm_10ms).unwrap())
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if query_audio_stats(&agent.control_tx)
                .await
                .headset_mic_allowed_frames
                >= 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Desktop + Both + mic=true 下应计入 headset_mic_allowed_frames");
    let st = query_audio_stats(&agent.control_tx).await;
    assert_eq!(virtual_mic_pushes.load(Ordering::Acquire), 1);
    assert_eq!(st.headset_mic_allowed_frames, 1);
    assert_eq!(st.headset_mic_buffered_bytes, AUDIO_PCM_10MS_BYTES);

    // 1b) Desktop + AudioOutputMode::Both + audio_mic_enabled = false
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: r#"{"audio":{"output":"both","mic":false}}"#.to_owned(),
        },
    )))
    .await;
    hmd.send_raw(&encode_mux_frame_bytes(mic_recv_ch, &pcm_10ms).unwrap())
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if query_audio_stats(&agent.control_tx)
                .await
                .headset_mic_blocked_policy
                >= 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Desktop + Both + mic=false 下应拦截计入 headset_mic_blocked_policy");
    let st = query_audio_stats(&agent.control_tx).await;
    assert_eq!(virtual_mic_pushes.load(Ordering::Acquire), 1);
    assert_eq!(st.headset_mic_allowed_frames, 1);
    assert_eq!(st.headset_mic_blocked_policy, 1);
    assert_eq!(st.headset_mic_buffered_bytes, 0);

    // 1c) Desktop + AudioOutputMode::Pc + audio_mic_enabled = true（含未对齐 3 字节坏帧校验）
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: r#"{"audio":{"output":"pc","mic":true}}"#.to_owned(),
        },
    )))
    .await;
    hmd.send_raw(&encode_mux_frame_bytes(mic_recv_ch, &pcm_10ms).unwrap())
        .await;
    hmd.send_raw(&encode_mux_frame_bytes(mic_recv_ch, &[1u8, 2, 3]).unwrap())
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let s = query_audio_stats(&agent.control_tx).await;
            if s.headset_mic_allowed_frames >= 2 && s.headset_mic_invalid_frames >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Desktop + Pc + mic=true 下应消费合法帧并拒收未对齐帧");
    assert_eq!(virtual_mic_pushes.load(Ordering::Acquire), 2);

    // 2) 阶段 2 VR 双目起流：核验 AudioTrack[1] 在 Pc / Both 与 mic = true / false 下均仅路由至虚拟麦克风
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "p0-vr-1".to_owned(),
        }),
    ))
    .await;
    let vr_req = loop {
        if let Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) =
            hmd.recv_next_ch1().await
            && r.action_type == SessionActionType::SteamVr.as_i32()
        {
            break *r;
        }
    };
    let vr_mic_ch = vr_req.session_param.as_ref().unwrap().audio_tracks[1]
        .transport
        .as_ref()
        .unwrap()
        .channel_id as u8;
    assert_eq!(vr_mic_ch, 3);

    // 2a) VR + Pc + mic=true
    hmd.send_raw(&encode_mux_frame_bytes(vr_mic_ch, &pcm_10ms).unwrap())
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if query_audio_stats(&agent.control_tx)
                .await
                .headset_mic_allowed_frames
                >= 3
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("VR + Pc + mic=true 应计入 headset_mic_allowed_frames");
    assert_eq!(virtual_mic_pushes.load(Ordering::Acquire), 3);

    // 2b) VR + Pc + mic=false
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: r#"{"audio":{"output":"pc","mic":false}}"#.to_owned(),
        },
    )))
    .await;
    hmd.send_raw(&encode_mux_frame_bytes(vr_mic_ch, &pcm_10ms).unwrap())
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if query_audio_stats(&agent.control_tx)
                .await
                .headset_mic_blocked_policy
                >= 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("VR + Pc + mic=false 应计入 headset_mic_blocked_policy");
    assert_eq!(virtual_mic_pushes.load(Ordering::Acquire), 3);

    // 2c) VR + Both + mic=true
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: r#"{"audio":{"output":"both","mic":true}}"#.to_owned(),
        },
    )))
    .await;
    hmd.send_raw(&encode_mux_frame_bytes(vr_mic_ch, &pcm_10ms).unwrap())
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if query_audio_stats(&agent.control_tx)
                .await
                .headset_mic_allowed_frames
                >= 4
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("VR + Both + mic=true 应计入 headset_mic_allowed_frames");

    let final_stats = query_audio_stats(&agent.control_tx).await;
    assert_eq!(
        virtual_mic_pushes.load(Ordering::Acquire),
        4,
        "头显麦克风上行通道合法帧必须精确推送至虚拟麦克风源"
    );
    assert_eq!(final_stats.headset_mic_allowed_frames, 4);
    assert_eq!(final_stats.headset_mic_blocked_policy, 2);
    assert_eq!(final_stats.headset_mic_invalid_frames, 1);

    agent.shutdown().await;
}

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

// =============================================================================
// 测试 6 [P1 回归]：单屏完整 7 步切分辨率 frame_index 仅归零 1 次，且 60 -> 90 fps 切换透传生效不归零
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_p1_desktop_7step_resize_resets_frame_index_once_and_fps_60_to_90_e2e() {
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
    let mut cfg = build_isolated_agent_config(&tmp, "p1-7step-fps");
    cfg.desktop_frame_provider_factory = Some(Arc::new(|_ctx, w, h| {
        Ok(Box::new(SyntheticDesktopProvider {
            width: w,
            height: h,
            frame_seq: 0,
        }))
    }));
    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;

    // 1) 起流 1280x720@60
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "s7-start".to_owned(),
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
    let start_req = match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => *r,
        other => panic!("期望 SetStreamingSessionParamRequest, 实际: {other:?}"),
    };
    let _ = hmd.recv_next_ch1().await; // StartDisplayStreamingResponse
    let sp = start_req.session_param.as_ref().unwrap();
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: start_req.request_id.clone(),
                action_type: SessionActionType::Desktop.as_i32(),
                session_param: Some(SessionParam {
                    session_id: sp.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: Vec::new(),
                    video_tracks: vec![VideoTrack {
                        track_id: sp.video_tracks[0].track_id.clone(),
                        display_or_eye_name: "359063537".to_owned(),
                        codec_param: sp.video_tracks[0].codec_param.clone(),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 5,
                        }),
                        framing: sp.video_tracks[0].framing.clone(),
                        src_width: 1280,
                        src_height: 720,
                        display_width: 1280,
                        display_height: 720,
                    }],
                    control_track: Some(ControlTrack {
                        track_id: sp.control_track.as_ref().unwrap().track_id.clone(),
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

    // 接收初始 3 帧 (0, 1, 2)
    let mut init_count = 0u32;
    while init_count < 3 {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            assert_eq!(hdr.frame_index, init_count);
            init_count += 1;
        }
    }

    // 2) 执行完整 7 步切分辨率 (1280x720@60 -> 640x360@60)：
    //    Step 1: SetDisplayResolutionRequest -> Step 2-3: Resp + Layout
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "s7-res".to_owned(),
            display_id: "359063537".to_owned(),
            resolution: Some(DisplayResolution {
                width: 640.0,
                height: 360.0,
                scale: 1.0,
            }),
        }),
    ))
    .await;

    let mut zero_resets = 0usize;
    let mut post_resize_last_fidx: Option<u32> = None;
    let mut post_resize_hevc = Vec::<u8>::new();
    let mut post_resize_frames = 0usize;

    let mut got_set_res_resp = false;
    let mut got_layout = false;
    while !(got_set_res_resp && got_layout) {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            if hdr.frame_index == 0 {
                zero_resets += 1;
                post_resize_last_fidx = Some(0);
                post_resize_hevc.extend_from_slice(bs);
                post_resize_frames = 1;
            } else if let Some(prev) = post_resize_last_fidx {
                assert_eq!(hdr.frame_index, prev + 1);
                post_resize_last_fidx = Some(hdr.frame_index);
                post_resize_hevc.extend_from_slice(bs);
                post_resize_frames += 1;
            }
        } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            match decode_ch1_event(&f.payload).unwrap() {
                Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(r)) => {
                    assert_eq!(r.result.unwrap().result_code, 0);
                    got_set_res_resp = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(_)) => {
                    got_layout = true;
                }
                _ => {}
            }
        }
    }

    // 等待切分辨率后的 frame_index=0 首帧先落地，再发 Step 4 ChangeDisplayStreamingParamRequest
    while post_resize_last_fidx.is_none_or(|v| v < 1) {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            if hdr.frame_index == 0 {
                zero_resets += 1;
                post_resize_last_fidx = Some(0);
                post_resize_hevc.extend_from_slice(bs);
                post_resize_frames = 1;
            } else if let Some(prev) = post_resize_last_fidx {
                assert_eq!(hdr.frame_index, prev + 1);
                post_resize_last_fidx = Some(hdr.frame_index);
                post_resize_hevc.extend_from_slice(bs);
                post_resize_frames += 1;
            }
        }
    }

    // Step 4: ChangeDisplayStreamingParamRequest(640x360@60) -> Step 5-6: SetStreamingSessionParamRequest + Resp
    let expected_60_kbps = compute_desktop_bitrate_kbps(640, 360, 60);
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::ChangeDisplayStreamingParamRequest(ChangeDisplayStreamingParamRequest {
            request_id: "s7-chg".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "359063537".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 640.0,
                    height: 360.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: expected_60_kbps,
                reason: None,
                capture_resolution: None,
            }],
        }),
    ))
    .await;

    let mut chg_session_req = None;
    let mut got_chg_resp = false;
    while chg_session_req.is_none() || !got_chg_resp {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            if hdr.frame_index == 0 {
                zero_resets += 1;
            }
            let prev = post_resize_last_fidx.unwrap();
            assert_eq!(
                hdr.frame_index,
                prev + 1,
                "Step 4 ChangeDisplayStreamingParamRequest 不得重复归零 frame_index"
            );
            post_resize_last_fidx = Some(hdr.frame_index);
            post_resize_hevc.extend_from_slice(bs);
            post_resize_frames += 1;
        } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            match decode_ch1_event(&f.payload).unwrap() {
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
                    chg_session_req = Some(*r);
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::ChangeDisplayStreamingParamResponse(r)) => {
                    assert_eq!(r.result.unwrap().result_code, 0);
                    got_chg_resp = true;
                }
                _ => {}
            }
        }
    }

    // Step 7: SetStreamingSessionParamResponse(Desktop)
    let chg_req = chg_session_req.unwrap();
    let chg_sp = chg_req.session_param.as_ref().unwrap();
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: chg_req.request_id.clone(),
                action_type: SessionActionType::Desktop.as_i32(),
                session_param: Some(SessionParam {
                    session_id: chg_sp.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: Vec::new(),
                    video_tracks: vec![VideoTrack {
                        track_id: chg_sp.video_tracks[0].track_id.clone(),
                        display_or_eye_name: "359063537".to_owned(),
                        codec_param: chg_sp.video_tracks[0].codec_param.clone(),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 5,
                        }),
                        framing: chg_sp.video_tracks[0].framing.clone(),
                        src_width: 640,
                        src_height: 360,
                        display_width: 640,
                        display_height: 360,
                    }],
                    control_track: Some(ControlTrack {
                        track_id: chg_sp.control_track.as_ref().unwrap().track_id.clone(),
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

    // 再收 3 帧核验 Step 7 也不归零
    let target_after_step7 = post_resize_last_fidx.unwrap() + 3;
    while post_resize_last_fidx.unwrap() < target_after_step7 {
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            if hdr.frame_index == 0 {
                zero_resets += 1;
            }
            let prev = post_resize_last_fidx.unwrap();
            assert_eq!(
                hdr.frame_index,
                prev + 1,
                "Step 7 SetStreamingSessionParamResponse 不得重复归零 frame_index"
            );
            post_resize_last_fidx = Some(hdr.frame_index);
            post_resize_hevc.extend_from_slice(bs);
            post_resize_frames += 1;
        }
    }
    assert_eq!(
        zero_resets, 1,
        "完整 7 步切分辨率流程中 frame_index 必须严格仅归零 1 次"
    );
    verify_bitstream_with_ffprobe_and_ffmpeg(
        &post_resize_hevc,
        "hevc",
        "hevc",
        640,
        384,
        post_resize_frames,
    );

    // 3) 物理屏请求超限 90 Hz 必须钳制到 60 Hz 上限（4K@60 / 81,920 kbps 约束），再验证 60 Hz -> 30 Hz 热切不归零 frame_index 且更新 SPS/VUI 为 30/1
    let bitrate_90 = compute_desktop_bitrate_kbps(640, 360, 90);
    let expected_clamped_60_kbps = compute_desktop_bitrate_kbps(640, 360, 60);
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::ChangeDisplayStreamingParamRequest(ChangeDisplayStreamingParamRequest {
            request_id: "s7-fps90-clamped".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "359063537".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 640.0,
                    height: 360.0,
                    scale: 1.0,
                }),
                frame_rate: 90,
                bitrate_kbps: bitrate_90,
                reason: None,
                capture_resolution: None,
            }],
        }),
    ))
    .await;

    let mut got_clamped_60_req = false;
    let clamp_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < clamp_deadline && !got_clamped_60_req {
        let f = hmd.recv_mux().await;
        if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            if let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))) =
                decode_ch1_event(&f.payload)
            {
                let vc = r.session_param.as_ref().unwrap().video_tracks[0]
                    .codec_param
                    .as_ref()
                    .unwrap();
                assert_eq!(vc.frame_rate, 60, "物理屏请求 90 Hz 必须钳制到 60 Hz 上限");
                assert_eq!(vc.bitrate_kbps, expected_clamped_60_kbps);
                got_clamped_60_req = true;
            }
            continue;
        }
        if f.channel == 0x05 {
            let (hdr, _) = split_video_frame_payload(&f.payload).unwrap();
            let prev = post_resize_last_fidx.unwrap();
            assert_eq!(hdr.frame_index, prev + 1);
            post_resize_last_fidx = Some(hdr.frame_index);
        }
    }
    assert!(
        got_clamped_60_req,
        "应收到物理屏钳制回 60 Hz 的 SetStreamingSessionParamRequest"
    );

    // 同分辨率物理屏合法切帧率 60 Hz -> 30 Hz：不归零 frame_index，且更新 SPS/VUI 为 30/1
    let bitrate_30 = compute_desktop_bitrate_kbps(640, 360, 30);
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::ChangeDisplayStreamingParamRequest(ChangeDisplayStreamingParamRequest {
            request_id: "s7-fps30".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "359063537".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 640.0,
                    height: 360.0,
                    scale: 1.0,
                }),
                frame_rate: 30,
                bitrate_kbps: bitrate_30,
                reason: None,
                capture_resolution: None,
            }],
        }),
    ))
    .await;

    let mut got_fps30_req = false;
    let mut fps30_hevc = Vec::<u8>::new();
    let mut fps30_frames = 0usize;
    let mut saw_fps30_idr = false;
    let fps_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < fps_deadline && !(got_fps30_req && saw_fps30_idr && fps30_frames >= 3) {
        let f = hmd.recv_mux().await;
        if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
            if let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))) =
                decode_ch1_event(&f.payload)
            {
                let vc = r.session_param.as_ref().unwrap().video_tracks[0]
                    .codec_param
                    .as_ref()
                    .unwrap();
                assert_eq!(vc.frame_rate, 30);
                got_fps30_req = true;
            }
            continue;
        }
        if f.channel != 0x05 {
            continue;
        }
        let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
        let prev = post_resize_last_fidx.unwrap();
        assert_eq!(
            hdr.frame_index,
            prev + 1,
            "仅切帧率 60 -> 30 不得归零 frame_index: prev={prev}, got={}",
            hdr.frame_index
        );
        post_resize_last_fidx = Some(hdr.frame_index);
        if !saw_fps30_idr && contains_hevc_idr_nal(bs) {
            saw_fps30_idr = true;
            fps30_hevc.extend_from_slice(bs);
            fps30_frames = 1;
        } else if saw_fps30_idr {
            fps30_hevc.extend_from_slice(bs);
            fps30_frames += 1;
        }
    }
    assert!(
        got_fps30_req,
        "应收到 30 Hz 的 SetStreamingSessionParamRequest"
    );
    assert!(
        saw_fps30_idr && fps30_frames >= 3,
        "切帧率 60 -> 30 后应平滑补发带新 SPS/VUI 参数集的 IDR 与后续帧"
    );
    verify_bitstream_with_ffprobe_and_ffmpeg(&fps30_hevc, "hevc", "hevc", 640, 384, fps30_frames);
    assert_eq!(
        probe_bitstream_r_frame_rate(&fps30_hevc, "hevc"),
        "30/1",
        "切帧率 60 -> 30 后输出码流 SPS/VUI r_frame_rate 应更新为 30/1"
    );

    agent.shutdown().await;
}

// =============================================================================
// 测试 7 [P1 回归]：编码器 reconfigure(60 -> 90 fps) 单元/真 GPU 验证 + VR 显式配置 HEVC 能力验证
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_p1_encoder_fps_60_to_90_reconfigure_and_vr_explicit_hevc_override_e2e() {
    // 1) 真 GPU VulkanVideoBackend 60 -> 90 fps 热更新验证（验证 config.fps、SPS/VUI 头部变化与 ffprobe 90/1）
    let _gpu_guard = M2B_GPU_LOCK.lock().await;
    let probe_ctx = match VulkanGpuContext::new_default() {
        Ok(ctx) => ctx,
        Err(err) => {
            eprintln!("[skip] 无可用 Vulkan GPU: {err}");
            return;
        }
    };
    if !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 ffmpeg");
        return;
    }

    let mut profiles_to_test = Vec::new();
    if probe_ctx.supports_vulkan_video_h265() {
        profiles_to_test.push(VideoCodecProfile::Hevc8Bit);
    }
    if probe_ctx.supports_vulkan_video_h264() {
        profiles_to_test.push(VideoCodecProfile::H264);
    }

    for profile in profiles_to_test {
        let mut enc_cfg = VideoEncoderConfig::new(profile, 640, 384, 60, 8_000_000);
        enc_cfg.gop_size = 0;
        let mut encoder = VulkanVideoBackend::new(Arc::clone(&probe_ctx), enc_cfg).unwrap();
        let mut preprocess = FramePreprocessPass::new(
            Arc::clone(&probe_ctx),
            640,
            384,
            profile.required_input_format(),
        )
        .unwrap();
        let header_60 = encoder.header_annex_b().to_vec();

        let rgba = vec![0x40u8; 640 * 384 * 4];
        let encode_one = |enc: &mut VulkanVideoBackend, pre: &mut FramePreprocessPass, pts: i64| {
            let uploaded = pre
                .upload_cpu_pixels(&rgba, 640, 384, 640 * 4, vk::Format::R8G8B8A8_UNORM)
                .unwrap();
            let target = enc.prepare_input_target();
            pre.process_frame(
                &PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: uploaded.image,
                        cached_view: Some(uploaded.view),
                        format: uploaded.format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    },
                    swap_rb: false,
                    flip_y: false,
                },
                None,
                Some(target),
                || {},
            )
            .unwrap();
            enc.encode_prepared_frame(pts).unwrap()
        };

        let expected_r_frame_rate = |fps: u32| match profile {
            // ITU-T H.264 Annex E 规范中 time_scale = 2 * fps (场时钟)，ffprobe 裸流 r_frame_rate 报告 2*fps/1
            VideoCodecProfile::H264 => format!("{}/1", fps * 2),
            VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => format!("{fps}/1"),
        };

        let mut seg60 = Vec::new();
        for i in 0..2i64 {
            seg60.extend_from_slice(
                &encode_one(&mut encoder, &mut preprocess, i * 16_666_667).annex_b_data,
            );
        }
        assert_eq!(
            probe_bitstream_r_frame_rate(&seg60, codec_ffmpeg_demuxer_name(profile)),
            expected_r_frame_rate(60),
            "{profile:?} 初始 60 fps 的 ffprobe r_frame_rate 不匹配"
        );
        assert_sps_vui_timing_matches(&seg60, profile, 60);

        // 仅改帧率 60 -> 90，分辨率不变
        encoder.reconfigure(640, 384, 90).unwrap();
        assert_eq!(encoder.config().fps, 90);
        assert_ne!(
            encoder.header_annex_b(),
            header_60.as_slice(),
            "{profile:?} 切换 60 -> 90 fps 后 SPS/VUI 参数集字节必须更新"
        );

        let mut seg90 = Vec::new();
        for i in 0..3i64 {
            let pkt = encode_one(&mut encoder, &mut preprocess, (i + 10) * 11_111_111);
            if i == 0 {
                assert!(
                    pkt.is_keyframe,
                    "切帧率后的首帧必须平滑补发带新 SPS/VUI 的 IDR"
                );
            }
            seg90.extend_from_slice(&pkt.annex_b_data);
        }
        let demux = codec_ffmpeg_demuxer_name(profile);
        verify_bitstream_with_ffprobe_and_ffmpeg(&seg90, demux, demux, 640, 384, 3);
        assert_eq!(
            probe_bitstream_r_frame_rate(&seg90, demux),
            expected_r_frame_rate(90),
            "{profile:?} 切换 60 -> 90 fps 后 ffprobe r_frame_rate 必须按规范更新"
        );
        assert_sps_vui_timing_matches(&seg90, profile, 90);
    }

    // 3) VR 显式配置 VideoCodecProfile::Hevc8Bit 仍可正常协商 codec=2 / "hevc"
    if probe_ctx.supports_vulkan_video_h265() {
        drop(probe_ctx);
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = build_isolated_agent_config(&tmp, "vr-hevc-override");
        cfg.vr_encode_config = VrStereoEncodeConfig {
            src_eye_width: 640,
            src_eye_height: 640,
            scaling_mode: VrEncodeScalingMode::LinearDirect,
            preferred_codec: VideoCodecProfile::Hevc8Bit,
            total_bitrate_mbps: 40,
            refresh_rate: 90,
        };
        let agent = start_agent_runtime(cfg).await.unwrap();
        let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
                request_id: "vr-hevc-1".to_owned(),
            }),
        ))
        .await;
        let vr_req = loop {
            if let Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) =
                hmd.recv_next_ch1().await
                && r.action_type == SessionActionType::SteamVr.as_i32()
            {
                break *r;
            }
        };
        assert!(vr_req.config_json.contains("\"hevc\""));
        let vr_sp = vr_req.session_param.unwrap();
        assert_eq!(
            vr_sp.video_tracks[0].codec_param.as_ref().unwrap().codec,
            VideoCodecKind::Hevc.as_i32()
        );
        assert_eq!(
            vr_sp.video_tracks[1].codec_param.as_ref().unwrap().codec,
            VideoCodecKind::Hevc.as_i32()
        );
        agent.shutdown().await;
    }
}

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

// =============================================================================
// 测试 9 [item:130 回归]：GPU ET-AADT 网格预压缩 + 实解反展开 1:1 长宽比还原 +
// 真实 /usr/bin/hello_xr -g Vulkan2 双目 H.264 编码解码与 60B ATW 位姿/时间戳同帧配对验证
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_et_aadt_gpu_aspect_roundtrip_and_hello_xr_vulkan2_stereo_60b_header_e2e() {
    let _gpu_guard = M2B_GPU_LOCK.lock().await;

    // 1) 校验全分辨率档位 ET-AADT 协商尺寸契约
    assert_eq!(
        VrStereoEncodeConfig::default().scaling_mode,
        VrEncodeScalingMode::EtAadt
    );
    // 严格核验全 8 档官方 (src -> effective -> coded = align_up_64(effective)) 分辨率契约
    let official_tiers = [
        (1728, 864, 896),
        (1920, 960, 960),
        (2208, 1104, 1152),
        (2592, 1296, 1344),
        (3120, 1300, 1344),
        (3480, 1450, 1472),
        (4320, 1800, 1856),
        (5184, 2160, 2176),
    ];
    for (src, eff, coded) in official_tiers {
        assert_eq!(
            VrEncodeScalingMode::EtAadt.compute_effective_extent(src, src),
            (eff, eff),
            "official effective extent mismatch for src={src}"
        );
        assert_eq!(
            VrEncodeScalingMode::EtAadt.compute_coded_extent(src, src),
            (coded, coded),
            "official 64-aligned coded extent mismatch for src={src}"
        );
    }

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

    // 2) GPU Compute ET-AADT 正向预压缩 + Vulkan Video 硬编 + ffmpeg 实解 + 头显网格反展开 1:1 比例回归：
    //    输入 1280x1280 纯黑背景上的居中 1:1 纯白正方框 [0.38, 0.62] x [0.38, 0.62]，
    //    以偏心非对称注视点 (0.60, 0.40) 预压缩编码至 640x640，验证：
    //    (a) 640x640 编码帧围绕 (0.60, 0.40) 发生了注视中心放大（0.24 -> ~0.43）与非对称移位；
    //    (b) 按同帧注视点 (0.60, 0.40) 执行头显 31x31 网格正向展开后，白框四边精确回到 [0.38, 0.62]，长宽比保持 1:1。
    {
        let src_dim = 1280u32;
        let coded_dim = 640u32;
        let mut rgba = vec![0u8; (src_dim * src_dim * 4) as usize];
        let lo_px = (src_dim as f32 * 0.38).round() as u32;
        let hi_px = (src_dim as f32 * 0.62).round() as u32;
        for y in 0..src_dim {
            for x in 0..src_dim {
                let off = ((y * src_dim + x) * 4) as usize;
                let inside = x >= lo_px && x < hi_px && y >= lo_px && y < hi_px;
                let val = if inside { 255u8 } else { 0u8 };
                rgba[off] = val;
                rgba[off + 1] = val;
                rgba[off + 2] = val;
                rgba[off + 3] = 255;
            }
        }

        let mut pass = FramePreprocessPass::new(
            Arc::clone(&probe_ctx),
            coded_dim,
            coded_dim,
            PreprocessOutputFormat::Nv12,
        )
        .expect("初始化 ET-AADT 测试 FramePreprocessPass 失败");
        let uploaded = pass
            .upload_cpu_pixels(
                &rgba,
                src_dim,
                src_dim,
                src_dim * 4,
                vk::Format::R8G8B8A8_UNORM,
            )
            .expect("上传校准图失败");
        let mut enc_cfg = VideoEncoderConfig::new(
            VideoCodecProfile::H264,
            coded_dim,
            coded_dim,
            90,
            40_000_000,
        );
        enc_cfg.gop_size = 0;
        let mut enc = VulkanVideoBackend::new(Arc::clone(&probe_ctx), enc_cfg)
            .expect("初始化 H.264 编码器失败");

        // 覆盖中心附近偏心点 [0.60, 0.40] 以及超出旧 [0.375, 0.625] 区间的官方边界注视中心 [0.20, 0.80] 与 [0.8125, 0.1875]
        for (case_idx, gaze_uv) in [
            [0.60_f32, 0.40_f32],
            [0.20_f32, 0.80_f32],
            [0.8125_f32, 0.1875_f32],
        ]
        .into_iter()
        .enumerate()
        {
            enc.request_idr();
            let target = enc.prepare_input_target();
            let input = PreprocessInputSource::Single {
                source: PreprocessTextureViewDesc {
                    image: uploaded.image,
                    cached_view: Some(uploaded.view),
                    format: uploaded.format,
                    array_layer: 0,
                    src_rect: PreprocessSourceRect::FULL,
                    current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                },
                swap_rb: false,
                flip_y: false,
            };
            pass.process_frame_with_warp(
                &input,
                None,
                PreprocessWarpConfig::EtAadt {
                    center_uv: gaze_uv,
                    large_size: false,
                    src_extent: Some((uploaded.width, uploaded.height)),
                },
                None,
                Some(target),
                || {},
            )
            .expect("执行 GPU ET-AADT 预处理失败");
            let pkt = enc
                .encode_prepared_frame((case_idx as i64 + 1) * 11_111_111)
                .expect("编码 ET-AADT 校准帧失败");
            let decoded_rgb = verify_bitstream_with_ffprobe_and_ffmpeg(
                &pkt.annex_b_data,
                "h264",
                "h264",
                coded_dim,
                coded_dim,
                1,
            );

            let sample_coded_luma = |u: f32, v: f32| -> f32 {
                let px = ((u.clamp(0.0, 1.0) * (coded_dim - 1) as f32).round() as usize)
                    .min((coded_dim - 1) as usize);
                let py = ((v.clamp(0.0, 1.0) * (coded_dim - 1) as f32).round() as usize)
                    .min((coded_dim - 1) as usize);
                let off = (py * (coded_dim as usize) + px) * 3;
                (f32::from(decoded_rgb[off])
                    + f32::from(decoded_rgb[off + 1])
                    + f32::from(decoded_rgb[off + 2]))
                    / 3.0
            };

            let mid_v = forward_et_aadt_mesh_1d(0.50, gaze_uv[1], false);
            let mid_u = forward_et_aadt_mesh_1d(0.50, gaze_uv[0], false);
            if case_idx == 0 {
                let mut coded_x_min = 1.0_f32;
                let mut coded_x_max = 0.0_f32;
                for step in 0..coded_dim {
                    let u = (step as f32 + 0.5) / coded_dim as f32;
                    if sample_coded_luma(u, mid_v) > 128.0 {
                        coded_x_min = coded_x_min.min(u);
                        coded_x_max = coded_x_max.max(u);
                    }
                }
                let coded_span_x = coded_x_max - coded_x_min;
                let coded_center_x = 0.5 * (coded_x_min + coded_x_max);
                assert!(
                    coded_span_x > 0.40 && coded_center_x < 0.482,
                    "GPU ET-AADT 编码帧在 g_x=0.60 下应将 0.24 白框扩展至 ~0.43 并左移中心至 ~0.471，实际 span={coded_span_x:.4}, center={coded_center_x:.4}"
                );
            }

            // 按头显同帧 31x31 网格反展开回屏幕空间 [0, 1]^2 后，测量白框四条边界与 1:1 长宽比
            let mut screen_x_min = 1.0_f32;
            let mut screen_x_max = 0.0_f32;
            let mut screen_y_min = 1.0_f32;
            let mut screen_y_max = 0.0_f32;
            let n_samples = 640u32;
            for i in 0..n_samples {
                let s = (i as f32 + 0.5) / n_samples as f32;
                let wu = forward_et_aadt_mesh_1d(s, gaze_uv[0], false);
                if sample_coded_luma(wu, mid_v) > 128.0 {
                    screen_x_min = screen_x_min.min(s);
                    screen_x_max = screen_x_max.max(s);
                }
                let wv = forward_et_aadt_mesh_1d(s, gaze_uv[1], false);
                if sample_coded_luma(mid_u, wv) > 128.0 {
                    screen_y_min = screen_y_min.min(s);
                    screen_y_max = screen_y_max.max(s);
                }
            }
            let width_span = screen_x_max - screen_x_min;
            let height_span = screen_y_max - screen_y_min;
            let aspect_ratio = width_span / height_span.max(1e-5);
            assert!(
                (screen_x_min - 0.38).abs() < 0.015
                    && (screen_x_max - 0.62).abs() < 0.015
                    && (screen_y_min - 0.38).abs() < 0.015
                    && (screen_y_max - 0.62).abs() < 0.015,
                "gaze={gaze_uv:?} 头显网格反展开后白框边界必须回到 [0.38, 0.62]^2: X=[{screen_x_min:.4}, {screen_x_max:.4}], Y=[{screen_y_min:.4}, {screen_y_max:.4}]"
            );
            assert!(
                (aspect_ratio - 1.0).abs() < 0.03,
                "gaze={gaze_uv:?} 头显反展开后正方形长宽比必须保持 1:1，实际 aspect_ratio={aspect_ratio:.4}"
            );
        }

        // 同时验证 P010 (10-bit) 着色器在 HD 档 (effective=1104, coded=1152) + Full Range + [0.8125, 0.1875] 极值注视中心下的精确几何还原与 48px 黑边裁剪契约
        let mut p010_pass = FramePreprocessPass::new(
            Arc::clone(&probe_ctx),
            1152,
            1152,
            PreprocessOutputFormat::P010,
        )
        .expect("初始化 P010 FramePreprocessPass 失败");
        p010_pass.set_color_range(pico_agent::preprocess::VideoColorRange::Full);
        let p010_gaze = [0.8125_f32, 0.1875_f32];
        let p010_input = PreprocessInputSource::Single {
            source: PreprocessTextureViewDesc {
                image: uploaded.image,
                cached_view: Some(uploaded.view),
                format: uploaded.format,
                array_layer: 0,
                src_rect: PreprocessSourceRect::FULL,
                current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            },
            swap_rb: false,
            flip_y: false,
        };
        let (y_bytes, _uv_bytes) = p010_pass
            .process_frame_with_warp(
                &p010_input,
                Some((1104, 1104)),
                PreprocessWarpConfig::EtAadt {
                    center_uv: p010_gaze,
                    large_size: false,
                    src_extent: Some((uploaded.width, uploaded.height)),
                },
                None,
                None,
                || {},
            )
            .and_then(|()| p010_pass.readback_planes_cpu())
            .expect("执行 P010 ET-AADT 预处理与回读失败");
        let read_p010_y10 = |px: usize, py: usize| -> u16 {
            let off = (py * 1152 + px) * 2;
            u16::from_le_bytes([y_bytes[off], y_bytes[off + 1]]) >> 6
        };
        // 右侧与底部 48px 对齐填充边在 Full Range P010 下 Y 恒为 0
        assert_eq!(read_p010_y10(1120, 500), 0);
        assert_eq!(read_p010_y10(500, 1120), 0);

        let sample_eff_y10 = |u_eff: f32, v_eff: f32| -> u16 {
            let px = ((u_eff.clamp(0.0, 1.0) * 1103.0).round() as usize).min(1103);
            let py = ((v_eff.clamp(0.0, 1.0) * 1103.0).round() as usize).min(1103);
            read_p010_y10(px, py)
        };
        let mid_v10 = forward_et_aadt_mesh_1d(0.50, p010_gaze[1], false);
        let mid_u10 = forward_et_aadt_mesh_1d(0.50, p010_gaze[0], false);
        let (mut sx_min, mut sx_max, mut sy_min, mut sy_max) = (1.0_f32, 0.0_f32, 1.0_f32, 0.0_f32);
        for i in 0..1104u32 {
            let s = (i as f32 + 0.5) / 1104.0;
            if sample_eff_y10(forward_et_aadt_mesh_1d(s, p010_gaze[0], false), mid_v10) > 512 {
                sx_min = sx_min.min(s);
                sx_max = sx_max.max(s);
            }
            if sample_eff_y10(mid_u10, forward_et_aadt_mesh_1d(s, p010_gaze[1], false)) > 512 {
                sy_min = sy_min.min(s);
                sy_max = sy_max.max(s);
            }
        }
        assert!(
            (sx_min - 0.38).abs() < 0.015
                && (sx_max - 0.62).abs() < 0.015
                && (sy_min - 0.38).abs() < 0.015
                && (sy_max - 0.62).abs() < 0.015,
            "P010 HD (1104/1152) gaze=[0.8125, 0.1875] 反展开后白框必须回到 [0.38, 0.62]^2: X=[{sx_min:.4}, {sx_max:.4}], Y=[{sy_min:.4}, {sy_max:.4}]"
        );
    }
    drop(probe_ctx);

    // 3) 真实 /usr/bin/hello_xr -g Vulkan2 接入隔离 pico-agent 默认 ET-AADT (1920->960) 全链路验证
    let hello_xr_bin = Path::new("/usr/bin/hello_xr");
    if !hello_xr_bin.is_file() {
        eprintln!("[skip] 未安装 /usr/bin/hello_xr，跳过真实 hello_xr -g Vulkan2 VR 推流解码验证");
        return;
    }
    let cdylib_path = locate_or_build_cdylib();
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = build_isolated_agent_config(&tmp, "hello-xr-et-aadt");
    // 使用默认 VrStereoEncodeConfig (1920x1920 -> EtAadt 960x960, H.264 60Mbps @ 90Hz)
    cfg.vr_encode_config = VrStereoEncodeConfig::default();
    let runtime_paths = cfg.runtime_paths.clone();
    let isolated_cfg_home = tmp.path().join("xdg-config");
    fs::create_dir_all(&isolated_cfg_home).unwrap();
    let manifest_path = tmp.path().join("openxr_pico_manifest.json");
    let manifest_json = serde_json::json!({
        "file_format_version": "1.0.0",
        "runtime": {
            "name": "pico-rs",
            "library_path": cdylib_path.to_str().expect("cdylib 路径非 UTF-8"),
        }
    });
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest_json).unwrap(),
    )
    .unwrap();

    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;

    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "hello-xr-vr-1".to_owned(),
        }),
    ))
    .await;

    let mut vr_session_req = None;
    let mut got_vr_start_resp = false;
    while !(vr_session_req.is_some() && got_vr_start_resp) {
        match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::SteamVr.as_i32() =>
            {
                vr_session_req = Some(*r);
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::StartSteamVrStreamingResponse(r)) => {
                assert_eq!(r.result.unwrap().result_code, 0);
                got_vr_start_resp = true;
            }
            _ => {}
        }
    }
    let vr_req = vr_session_req.unwrap();
    let vr_sp = vr_req.session_param.as_ref().unwrap();
    assert_eq!(vr_sp.video_tracks.len(), 2);
    for vt in &vr_sp.video_tracks {
        assert_eq!(vt.src_width, 1920);
        assert_eq!(vt.src_height, 1920);
        assert_eq!(vt.display_width, 960);
        assert_eq!(vt.display_height, 960);
        let cp = vt.codec_param.as_ref().unwrap();
        assert_eq!(cp.coded_width, 960);
        assert_eq!(cp.coded_height, 960);
    }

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
                            src_width: 1920,
                            src_height: 1920,
                            display_width: 960,
                            display_height: 960,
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
                            src_width: 1920,
                            src_height: 1920,
                            display_width: 960,
                            display_height: 960,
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

    const HELLO_HMD_TS_NS: u64 = 208_500_123_456_789;
    let world_q_raw = [0.0850_f32, -0.2450_f32, 0.0420_f32, 0.9648_f32];
    let qn = (world_q_raw
        .iter()
        .map(|v| f64::from(*v).powi(2))
        .sum::<f64>())
    .sqrt() as f32;
    let world_q = [
        world_q_raw[0] / qn,
        world_q_raw[1] / qn,
        world_q_raw[2] / qn,
        world_q_raw[3] / qn,
    ];
    let world_pos = [-0.125_f32, 1.585_f32, 0.210_f32];

    let sync_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::SyncManagerStats(SyncManagerStatsEvent {
            hmd_vsync_timestamp_ns: HELLO_HMD_TS_NS + 24_000_000,
            estimated_refresh_hz: 90.0,
            vsync_phase_or_interval_ns: 24_000_000,
        }),
    )
    .unwrap();
    let pose_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::DevicePose(DevicePoseEvent {
            poses: vec![TrackedDevicePose {
                device_type: TrackedDeviceType::HmdPrimary.as_i32(),
                sub_index: 0,
                is_valid: true,
                timestamp_ns: HELLO_HMD_TS_NS,
                position_m: Some(WireVec3f {
                    x: world_pos[0],
                    y: world_pos[1],
                    z: world_pos[2],
                }),
                orientation_xyzw: Some(WireQuatf {
                    qx: world_q[0],
                    qy: world_q[1],
                    qz: world_q[2],
                    qw: world_q[3],
                }),
                linear: None,
                angular: None,
                location_flags: 0,
            }],
        }),
    )
    .unwrap();
    // 故意发送超界正切角验证官方第一级 u 空间 [0.1875, 0.8125] 限幅，再发眨眼帧验证注视保持
    let eye_extreme_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::EyeTrackingData(Box::new(EyeTrackingDataEvent {
            timestamp_ns: HELLO_HMD_TS_NS,
            et_khr_available: true,
            et_khr: None,
            eye_tracking_active: true,
            binocular_gaze_data: Some(BinocularGazeData {
                left_eye_status_mask: EYE_STATUS_FULL_TRACKED,
                right_eye_status_mask: EYE_STATUS_FULL_TRACKED,
                combined_status_mask: EYE_COMBINED_TRACKED,
                left_gaze_origin_m: None,
                right_gaze_origin_m: None,
                combined_gaze_origin_m: None,
                left_gaze_dir: None,
                right_gaze_dir: None,
                combined_gaze_dir: None,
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
                left_gaze_x: 1.8,
                left_gaze_y: 0.08,
                right_gaze_x: -1.8,
                right_gaze_y: -0.08,
            }),
        })),
    )
    .unwrap();
    let eye_blink_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::EyeTrackingData(Box::new(EyeTrackingDataEvent {
            timestamp_ns: HELLO_HMD_TS_NS + 11_111_111,
            et_khr_available: true,
            et_khr: None,
            eye_tracking_active: true,
            binocular_gaze_data: Some(BinocularGazeData {
                left_eye_status_mask: 0,
                right_eye_status_mask: 0,
                combined_status_mask: 0,
                left_gaze_origin_m: None,
                right_gaze_origin_m: None,
                combined_gaze_origin_m: None,
                left_gaze_dir: None,
                right_gaze_dir: None,
                combined_gaze_dir: None,
                left_eye_openness: 0.0,
                right_eye_openness: 0.0,
                left_pupil_diameter_mm: 0.0,
                right_pupil_diameter_mm: 0.0,
                reserved_14: Vec::new(),
                reserved_15: Vec::new(),
                legacy_lhs_gaze_dir: None,
                legacy_gaze_valid: false,
                left_pupil_sensor_uv: None,
                right_pupil_sensor_uv: None,
            }),
            eye_gaze_2d: Some(EyeGazeData2D {
                left_gaze_x: -2.0,
                left_gaze_y: -2.0,
                right_gaze_x: 2.0,
                right_gaze_y: 2.0,
            }),
        })),
    )
    .unwrap();
    hmd.send_raw(&sync_mux).await;
    hmd.send_raw(&pose_mux).await;
    hmd.send_raw(&eye_extreme_mux).await;
    hmd.send_raw(&eye_blink_mux).await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut child = Command::new(hello_xr_bin)
        .args(["-g", "Vulkan2"])
        .env("XR_RUNTIME_JSON", &manifest_path)
        .env(ENV_RUNTIME_DIR, runtime_paths.base_dir())
        .env("XDG_CONFIG_HOME", &isolated_cfg_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动隔离 /usr/bin/hello_xr -g Vulkan2 失败");

    let target_pairs = 10usize;
    let mut left_headers = Vec::<VideoFrameHeader>::new();
    let mut right_headers = Vec::<VideoFrameHeader>::new();
    let mut left_bs = Vec::<u8>::new();
    let mut right_bs = Vec::<u8>::new();
    let collect_deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < collect_deadline
        && (left_headers.len() < target_pairs || right_headers.len() < target_pairs)
    {
        if let Some(status) = child.try_wait().expect("检查 hello_xr 进程失败") {
            panic!("hello_xr -g Vulkan2 在推满双目帧前提前退出: {status}");
        }
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            left_headers.push(hdr);
            left_bs.extend_from_slice(bs);
        } else if f.channel == 0x07 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            right_headers.push(hdr);
            right_bs.extend_from_slice(bs);
        }
    }

    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write as _;
        let _ = stdin.write_all(b"\n");
        let _ = stdin.flush();
    }
    let hello_out = tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .unwrap()
        .expect("等待 hello_xr 退出失败");
    assert!(
        hello_out.status.success(),
        "hello_xr -g Vulkan2 退出码非零: {}\n{}",
        hello_out.status,
        String::from_utf8_lossy(&hello_out.stderr)
    );
    assert!(
        left_headers.len() >= target_pairs && right_headers.len() >= target_pairs,
        "hello_xr 实推帧数不足: left={}, right={}",
        left_headers.len(),
        right_headers.len()
    );

    for idx in 0..target_pairs {
        let lh = left_headers[idx];
        let rh = right_headers[idx];
        assert_eq!(lh.frame_index, idx as u32);
        assert_eq!(rh.frame_index, idx as u32);
        assert_eq!(
            lh.timestamp_ns, HELLO_HMD_TS_NS,
            "左眼 60B 包头 [40..48] 必须精确透传渲染帧配对的头显时间戳"
        );
        assert_eq!(
            rh.timestamp_ns, HELLO_HMD_TS_NS,
            "右眼 60B 包头 [40..48] 必须精确透传渲染帧配对的头显时间戳"
        );
        for c in 0..4 {
            assert!(
                (lh.pose_quat_xyzw[c] - world_q[c]).abs() < 1e-3,
                "左眼 60B 包头必须回填还原回世界系后的正号 +q: got {:?}, expected {:?}",
                lh.pose_quat_xyzw,
                world_q
            );
            assert!(
                (rh.pose_quat_xyzw[c] - world_q[c]).abs() < 1e-3,
                "右眼 60B 包头必须回填还原回世界系后的正号 +q: got {:?}, expected {:?}",
                rh.pose_quat_xyzw,
                world_q
            );
        }
        for c in 0..3 {
            assert!(
                (lh.pose_pos_xyz[c] - world_pos[c]).abs() < 1e-3,
                "60B 包头位置必须消去单眼瞳距并精确还原头显中心世界位置: got {:?}, expected {:?}",
                lh.pose_pos_xyz,
                world_pos
            );
            assert!((rh.pose_pos_xyz[c] - world_pos[c]).abs() < 1e-3);
        }
        // 验证官方 [0.1875, 0.8125] 限幅与眨眼保持生效：左眼 u 钳制在 0.8125（未被眨眼帧 (-2,-2) 拉回），右眼 u 钳制在 0.1875
        assert_eq!(lh.foveation_uv[0], 0.8125);
        assert_eq!(rh.foveation_uv[0], 0.1875);
        assert!((0.1875..=0.8125).contains(&lh.foveation_uv[1]));
        assert!((0.1875..=0.8125).contains(&rh.foveation_uv[1]));
    }

    // 4) ffprobe + ffmpeg 严格实解 hello_xr 双目 960x960 H.264 码流，并确认渲染出真实非全黑 3D 场景像素
    let left_rgb =
        verify_bitstream_with_ffprobe_and_ffmpeg(&left_bs, "h264", "h264", 960, 960, target_pairs);
    let right_rgb =
        verify_bitstream_with_ffprobe_and_ffmpeg(&right_bs, "h264", "h264", 960, 960, target_pairs);
    let max_l = left_rgb.iter().copied().max().unwrap_or(0);
    let max_r = right_rgb.iter().copied().max().unwrap_or(0);
    assert!(
        max_l > 32 && max_r > 32,
        "hello_xr -g Vulkan2 编码解码后的双目 960x960 画面必须包含非黑 3D 场景内容: max_l={max_l}, max_r={max_r}"
    );

    agent.shutdown().await;
}
