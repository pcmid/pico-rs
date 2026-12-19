use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::BytesMut;
use pico_agent::audio::{AudioError, AudioIoBackend, DownlinkCaptureMode, PcmFrame10ms};
use pico_agent::clipboard::{ClipboardBackend, ClipboardError};
use pico_agent::tray::{TrayBackend, TrayMenuSnapshot};
use pico_agent::wireless_stream::DesktopFrameProvider;

use pico_ipc::control::{
    ControlClientMessage, ControlCommand, ControlHandshake, ControlServerMessage,
    DiagnosticLogLevel, encode_control_frame, try_decode_control_frame,
};
use pico_ipc::version::IpcVersion;
use pico_protocol::ch0::{
    CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PDC, SWITCH_NAME_PICO_CONNECT,
    build_allocate_switch_channel_request, build_allocate_switch_channel_response,
    build_connect_peer_service_request, decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::clipboard::{NormalizedClipboard, RawClipboardCandidate};
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, MuxFrame, Prc1Preamble, encode_mux_frame_bytes,
    try_decode_mux_frame,
};
use pico_protocol::messages::{
    ApplyConnectPermissionRequest, ConnectPeerServiceRequest, ConnectToExternalDeviceRequest,
    ConnectionType, DEFAULT_APP_VERSION_CODE, DEFAULT_APP_VERSION_NAME, DEFAULT_SERVICE_VERSION,
    DeviceInfo, PicoConnectAppInfo, ServiceInfo, ServiceType,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};

pub(crate) struct TestPatternFrameProvider {
    pending_frames: u32,
    tile_rgba: Vec<u8>,
}

impl TestPatternFrameProvider {
    const TILE_SIDE: u32 = 64;

    pub(crate) fn new() -> Self {
        let pixel_count = (Self::TILE_SIDE as usize) * (Self::TILE_SIDE as usize);
        let tile_rgba = [48u8, 128u8, 210u8, 255u8].repeat(pixel_count);
        Self {
            pending_frames: 1,
            tile_rgba,
        }
    }
}

impl DesktopFrameProvider for TestPatternFrameProvider {
    fn next_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<pico_agent::desktop_capture::CapturedDesktopFrame>, String> {
        if self.pending_frames == 0 {
            std::thread::sleep(timeout.min(Duration::from_millis(15)));
            return Ok(None);
        }
        self.pending_frames -= 1;
        Ok(Some(pico_agent::desktop_capture::CapturedDesktopFrame {
            tier: pico_agent::desktop_capture::DesktopCaptureTier::WlrScreencopy,
            width: Self::TILE_SIDE,
            height: Self::TILE_SIDE,
            timestamp_ns: pico_ipc::time::MonotonicNs::now(),
            damage_rects: Vec::new(),
            backing: pico_agent::desktop_capture::CapturedFrameBacking::CpuPixels {
                pixels: self.tile_rgba.clone(),
                stride_bytes: Self::TILE_SIDE * 4,
                vk_format: ash::vk::Format::R8G8B8A8_UNORM,
                swap_rb: false,
                flip_y: false,
            },
        }))
    }

    fn notify_frame_needed(&mut self, _visible_width: u32, _visible_height: u32) {
        self.pending_frames = self.pending_frames.max(1);
    }
}

pub(crate) fn make_tone_pcm(byte_len: usize, sample_val: i16) -> Vec<u8> {
    let mut buf = Vec::with_capacity(byte_len);
    let le = sample_val.to_le_bytes();
    while buf.len() + 2 <= byte_len {
        buf.extend_from_slice(&le);
    }
    if buf.len() < byte_len {
        buf.push(0);
    }
    buf
}

pub(crate) fn read_i16_samples(pcm: &[u8]) -> Vec<i16> {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes(*c))
        .collect()
}

#[derive(Debug, Default)]
pub(crate) struct RecordingAudioState {
    pub(crate) downlink_modes: Vec<DownlinkCaptureMode>,
    pub(crate) active_downlink_tx: Option<tokio::sync::mpsc::Sender<PcmFrame10ms>>,
    pub(crate) virtual_mic_configs: Vec<(bool, bool)>,
    pub(crate) virtual_mic_frames: Vec<Vec<u8>>,
    pub(crate) virtual_mic_flushes: usize,
    pub(crate) stop_streams_calls: usize,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RecordingAudioBackend {
    pub(crate) state: Arc<Mutex<RecordingAudioState>>,
}

impl AudioIoBackend for RecordingAudioBackend {
    fn is_available(&self) -> bool {
        true
    }

    fn stop_streams(&mut self) {
        let mut st = self.state.lock().unwrap();
        st.stop_streams_calls += 1;
        st.active_downlink_tx = None;
    }

    fn configure_downlink_capture(
        &mut self,
        mode: DownlinkCaptureMode,
        pcm_tx: Option<tokio::sync::mpsc::Sender<PcmFrame10ms>>,
    ) -> Result<(), AudioError> {
        let mut st = self.state.lock().unwrap();
        let same_tx = match (&st.active_downlink_tx, &pcm_tx) {
            (Some(a), Some(b)) => a.same_channel(b),
            (None, None) => true,
            _ => false,
        };
        if st.downlink_modes.last().copied() != Some(mode) || !same_tx {
            if st.downlink_modes.last().copied() != Some(mode) {
                st.downlink_modes.push(mode);
            }
            st.active_downlink_tx = pcm_tx;
        }
        Ok(())
    }

    fn configure_virtual_mic(&mut self, active: bool, muted: bool) -> Result<(), AudioError> {
        self.state
            .lock()
            .unwrap()
            .virtual_mic_configs
            .push((active, muted));
        Ok(())
    }

    fn push_virtual_mic_pcm(&mut self, pcm_s16le: &[u8]) -> Result<(), AudioError> {
        self.state
            .lock()
            .unwrap()
            .virtual_mic_frames
            .push(pcm_s16le.to_vec());
        Ok(())
    }

    fn flush_virtual_mic(&mut self) {
        let mut st = self.state.lock().unwrap();
        st.virtual_mic_flushes += 1;
        st.virtual_mic_frames.clear();
    }
}

#[derive(Debug, Default)]
pub(crate) struct NullClipboard;
impl ClipboardBackend for NullClipboard {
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
pub(crate) struct NullTray;
impl TrayBackend for NullTray {
    fn is_host_registered(&self) -> bool {
        false
    }
    fn update_menu(&mut self, _snapshot: &TrayMenuSnapshot) {}
}

pub(crate) async fn send_mux_frame(stream: &mut TcpStream, ch: u8, payload: &[u8]) {
    let bytes = encode_mux_frame_bytes(ch, payload).unwrap();
    stream.write_all(&bytes).await.unwrap();
}

pub(crate) async fn read_mux_frame(
    stream: &mut TcpStream,
    buf: &mut BytesMut,
    timeout: Duration,
) -> MuxFrame {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(frame) = try_decode_mux_frame(buf).unwrap() {
            return frame;
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for TCP mux frame");
        let mut tmp = [0u8; 8192];
        let n = tokio::time::timeout(rem, stream.read(&mut tmp))
            .await
            .expect("read mux timeout")
            .unwrap();
        assert!(n > 0, "TCP peer closed unexpectedly");
        buf.extend_from_slice(&tmp[..n]);
    }
}

pub(crate) async fn handshake_and_authorize_mock_headset(
    tcp_addr: SocketAddr,
) -> (TcpStream, BytesMut) {
    let mut tcp = TcpStream::connect(tcp_addr).await.unwrap();
    let mut rx_buf = BytesMut::with_capacity(64 * 1024);

    // PRC1 + Ch0 ConnectPeerService + AllocateSwitchChannel(PICOConnect=1, PDC=2)
    let prc1 = Prc1Preamble::new([0xA1, 0xB2, 0xC3, 0xD4, 0x01, 0x02, 0x03, 0x04]);
    tcp.write_all(&prc1.encode_frame()).await.unwrap();

    let connect_peer = build_connect_peer_service_request(
        1,
        &ConnectPeerServiceRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd-audio-abr-test".to_owned(),
                device_name: "PICO Space Pro".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "6.3.1".to_owned(),
            }),
            service_info: Some(ServiceInfo {
                service_id: "hmd_audio_abr".to_owned(),
                service_name: "PICO".to_owned(),
                service_version: DEFAULT_SERVICE_VERSION.to_owned(),
                service_type: ServiceType::StreamingServiceMrExternal.as_i32(),
            }),
            connection_id: "connAA1".to_owned(),
            session_token: String::new(),
        },
    )
    .encode_mux_frame()
    .unwrap();
    tcp.write_all(&connect_peer).await.unwrap();

    // 等待 PC ConnectPeerServiceResponse 与 AllocateSwitchChannel("PICOConnect", 1) 并回复
    let mut got_connect_resp = false;
    let mut got_alloc_req = false;
    while !(got_connect_resp && got_alloc_req) {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_CH0 {
            match Ch0Packet::decode(&frame.payload).unwrap() {
                Ch0Packet::Response { .. } => got_connect_resp = true,
                Ch0Packet::Request { cmd, seq, payload } if cmd == CMD_PROCESS_SERVICE_REQUEST => {
                    let alloc = decode_allocate_switch_channel(&payload).unwrap();
                    assert_eq!(alloc.service_name, SWITCH_NAME_PICO_CONNECT);
                    let ok = build_allocate_switch_channel_response(seq)
                        .encode_mux_frame()
                        .unwrap();
                    tcp.write_all(&ok).await.unwrap();
                    got_alloc_req = true;
                }
                _ => {}
            }
        }
    }

    // 头显声明保留 PDC=2，并等待 PDC 响应与 ResetConnectPermission
    let alloc_pdc = build_allocate_switch_channel_request(2, SWITCH_NAME_PDC, 2)
        .encode_mux_frame()
        .unwrap();
    tcp.write_all(&alloc_pdc).await.unwrap();
    let mut got_pdc_ack = false;
    let mut got_reset_perm = false;
    while !(got_pdc_ack && got_reset_perm) {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_CH0 {
            if let Ok(Ch0Packet::Response { seq: 2, .. }) = Ch0Packet::decode(&frame.payload) {
                got_pdc_ack = true;
            }
        } else if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && matches!(
                decode_ch1_event(&frame.payload),
                Ok(Ch1EventEnvelope::PreAuth(
                    PreAuthCh1Event::ResetConnectPermission(_)
                ))
            )
        {
            got_reset_perm = true;
        }
    }

    // Ch1 ApplyConnectPermissionRequest -> 等待 ApplyConnectPermissionResponse -> ConnectToExternalDeviceRequest
    let perm = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionRequest(
        ApplyConnectPermissionRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd-audio-abr-test".to_owned(),
                device_name: "PICO Space Pro".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "6.3.1".to_owned(),
            }),
            connection_type: ConnectionType::Tcp.as_i32(),
            token: String::new(),
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &perm).unwrap())
        .await
        .unwrap();
    loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && matches!(
                decode_ch1_event(&frame.payload),
                Ok(Ch1EventEnvelope::PreAuth(
                    PreAuthCh1Event::ApplyConnectPermissionResponse(_)
                ))
            )
        {
            break;
        }
    }

    let conn_req = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(Box::new(
        ConnectToExternalDeviceRequest {
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            local_address: "127.0.0.1".to_owned(),
            peer_address: "127.0.0.1".to_owned(),
            is_only_km_reverse_control: false,
            hmd_device_info: Some(DeviceInfo {
                device_id: "hmd-audio-abr-test".to_owned(),
                device_name: "PICO Space Pro".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "6.3.1".to_owned(),
            }),
            app_info: Some(PicoConnectAppInfo {
                app_version_code: DEFAULT_APP_VERSION_CODE,
                app_version_name: DEFAULT_APP_VERSION_NAME.to_owned(),
                platform_type: "Android".to_owned(),
                platform_version_name: "14".to_owned(),
                cpu_model: "arm64".to_owned(),
                memory_size: "12GB".to_owned(),
                graphics_card: "Mobile GPU".to_owned(),
            }),
        },
    )));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &conn_req).unwrap())
        .await
        .unwrap();

    loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && matches!(
                decode_ch1_event(&frame.payload),
                Ok(Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(
                    _
                )))
            )
        {
            break;
        }
    }
    (tcp, rx_buf)
}

pub(crate) async fn send_gui_command(gui_sock: &std::path::Path, cmd: ControlCommand) {
    let mut stream = UnixStream::connect(gui_sock).await.unwrap();
    let hs = encode_control_frame(&ControlClientMessage::Handshake(ControlHandshake {
        client_version: IpcVersion::CURRENT,
        initial_log_level: DiagnosticLogLevel::Warn,
    }))
    .unwrap();
    stream.write_all(&hs).await.unwrap();

    let mut buf = BytesMut::with_capacity(16 * 1024);
    let mut got_ack = false;
    while !got_ack {
        let mut tmp = [0u8; 4096];
        let n = stream.read(&mut tmp).await.unwrap();
        assert!(n > 0);
        buf.extend_from_slice(&tmp[..n]);
        while let Some(msg) = try_decode_control_frame::<ControlServerMessage>(&mut buf).unwrap() {
            if matches!(msg, ControlServerMessage::HandshakeAck(_)) {
                got_ack = true;
                break;
            }
        }
    }

    let req = encode_control_frame(&ControlClientMessage::Request {
        request_id: 1,
        command: cmd,
    })
    .unwrap();
    stream.write_all(&req).await.unwrap();

    loop {
        while let Some(msg) = try_decode_control_frame::<ControlServerMessage>(&mut buf).unwrap() {
            if let ControlServerMessage::Response {
                request_id: 1,
                result,
            } = msg
            {
                assert!(result.is_ok(), "GUI command failed: {result:?}");
                return;
            }
        }
        let mut tmp = [0u8; 4096];
        let n = stream.read(&mut tmp).await.unwrap();
        assert!(n > 0);
        buf.extend_from_slice(&tmp[..n]);
    }
}
