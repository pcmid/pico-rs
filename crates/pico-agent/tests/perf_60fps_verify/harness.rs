use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pico_agent::audio::AudioIoBackend;
use pico_agent::clipboard::{ClipboardBackend, ClipboardError};
use pico_agent::tray::{TrayBackend, TrayMenuSnapshot};
use pico_ipc::control::{
    ControlClientMessage, ControlHandshake, ControlServerMessage, DaemonStateView,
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
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, MuxFrame, Prc1Preamble, try_decode_mux_frame,
};
use pico_protocol::messages::{
    ApplyConnectPermissionRequest, ConnectPeerServiceRequest, ConnectToExternalDeviceRequest,
    ConnectionType, DEFAULT_APP_VERSION_CODE, DEFAULT_APP_VERSION_NAME, DEFAULT_SERVICE_VERSION,
    DeviceInfo, PicoConnectAppInfo, ServiceInfo, ServiceType,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};

pub(crate) static PERF_GPU_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    fn write_normalized(&self, _payload: &NormalizedClipboard) -> Result<(), ClipboardError> {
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

/// 生成每帧剧烈变化的 4K 动态测试图（移动色块 + 对角渐变 + 高频条纹，杜绝静态帧作弊）。
pub(crate) fn build_dynamic_4k_rgba(width: u32, height: u32, frame_idx: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut out = vec![0u8; w * h * 4];
    let shift_x = ((frame_idx as usize) * 53) % w;
    let shift_y = ((frame_idx as usize) * 37) % h;
    let block_x = ((frame_idx as usize) * 97) % w.saturating_sub(640).max(1);
    let block_y = ((frame_idx as usize) * 71) % h.saturating_sub(480).max(1);
    let phase = (frame_idx.wrapping_mul(19) & 0xFF) as u8;

    for y in 0..h {
        let row = &mut out[y * w * 4..(y + 1) * w * 4];
        let in_block_y = y >= block_y && y < block_y + 480;
        let gy = (((y + shift_y) * 255) / h) as u8;
        let stripe_y = ((y + shift_y) >> 3) & 1;
        for x in 0..w {
            let off = x * 4;
            if in_block_y && x >= block_x && x < block_x + 640 {
                // 高对比度移动前景块 + 高频棋盘纹理
                let checker = (((x + shift_x) >> 2) ^ stripe_y) & 1;
                if checker == 0 {
                    row[off] = 245u8.wrapping_sub(phase >> 1);
                    row[off + 1] = 32u8.wrapping_add(phase >> 2);
                    row[off + 2] = 220u8.wrapping_sub(phase >> 2);
                } else {
                    row[off] = 20u8.wrapping_add(phase >> 2);
                    row[off + 1] = 235u8.wrapping_sub(phase >> 2);
                    row[off + 2] = 40u8.wrapping_add(phase >> 1);
                }
                row[off + 3] = 255;
            } else {
                // 连续滚动彩虹渐变 + 高频细条纹
                let gx = (((x + shift_x) * 255) / w) as u8;
                let fine = if ((x + y + shift_x) & 7) == 0 {
                    48u8
                } else {
                    0u8
                };
                row[off] = gx.wrapping_add(phase).saturating_add(fine);
                row[off + 1] = gy.wrapping_sub(phase >> 1);
                row[off + 2] = (gx ^ gy).wrapping_add(fine);
                row[off + 3] = 255;
            }
        }
    }
    out
}

/// 生成 6 块纯色校准图（黑 / 白 / 中灰 / 红 / 绿 / 蓝），用于严格核验 Full Range 与 Limited Range 色彩还原。
/// 布局：上排 3 块 `[黑(0,0,0), 白(255,255,255), 中灰(128,128,128)]`，下排 3 块 `[红(255,0,0), 绿(0,255,0), 蓝(0,0,255)]`。
pub(crate) fn build_six_patch_color_chart_rgba(width: u32, height: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let bottom = y >= h / 2;
        for x in 0..w {
            let col = (x * 3) / w;
            let rgb = match (bottom, col) {
                (false, 0) => [0u8, 0, 0],
                (false, 1) => [255, 255, 255],
                (false, _) => [128, 128, 128],
                (true, 0) => [255, 0, 0],
                (true, 1) => [0, 255, 0],
                (true, _) => [0, 0, 255],
            };
            let off = (y * w + x) * 4;
            out[off] = rgb[0];
            out[off + 1] = rgb[1];
            out[off + 2] = rgb[2];
            out[off + 3] = 255;
        }
    }
    out
}

pub(crate) fn ffprobe_color_range(annex_b: &[u8], demuxer: &str) -> Option<String> {
    let mut child = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-f",
            demuxer,
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=color_range,color_space,color_primaries,color_transfer",
            "-of",
            "default=noprint_wrappers=1",
            "pipe:0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let bytes = annex_b.to_vec();
    let writer = child.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || {
            use std::io::Write as _;
            let _ = stdin.write_all(&bytes);
        })
    });
    let output = child.wait_with_output().ok()?;
    if let Some(h) = writer {
        let _ = h.join();
    }
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Some(val) = line.strip_prefix("color_range=") {
            return Some(val.trim().to_owned());
        }
    }
    None
}

pub(crate) fn percentile_ms(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

pub(crate) fn assert_rgb_close(actual: [f64; 3], expected: [f64; 3], max_err: f64, label: &str) {
    for (ch, name) in [(0usize, "R"), (1, "G"), (2, "B")] {
        let diff = (actual[ch] - expected[ch]).abs();
        assert!(
            diff <= max_err,
            "[{label}] {name} 通道偏差超限: actual={actual:.2?}, expected={expected:.2?}, diff={diff:.2} > {max_err}"
        );
    }
}

pub(crate) struct MockHmd {
    pub(crate) stream: TcpStream,
    pub(crate) rx_buf: BytesMut,
    ch0_seq: u32,
}

impl MockHmd {
    pub(crate) async fn connect_and_authorize(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).await.expect("连接隔离 TCP 失败");
        let mut hmd = Self {
            stream,
            rx_buf: BytesMut::with_capacity(64 * 1024),
            ch0_seq: 1,
        };
        let prc1 = Prc1Preamble::new([0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        hmd.stream.write_all(&prc1.encode_frame()).await.unwrap();

        let req = ConnectPeerServiceRequest {
            device_info: Some(DeviceInfo {
                device_id: "PERF-HMD-SN-001".to_owned(),
                device_name: "swan".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "5.12.0".to_owned(),
            }),
            service_info: Some(ServiceInfo {
                service_id: "hmd_perf_001".to_owned(),
                service_name: "StreamingServiceAndroid".to_owned(),
                service_version: DEFAULT_SERVICE_VERSION.to_owned(),
                service_type: ServiceType::Default.as_i32(),
            }),
            connection_id: "perf001".to_owned(),
            session_token: "perf-token-001".to_owned(),
        };
        let pkt = build_connect_peer_service_request(hmd.next_seq(), &req);
        hmd.send_raw(&pkt.encode_mux_frame().unwrap()).await;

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
        let pdc_seq = hmd.next_seq();
        let pdc_req = build_allocate_switch_channel_request(pdc_seq, SWITCH_NAME_PDC, 2);
        hmd.send_raw(&pdc_req.encode_mux_frame().unwrap()).await;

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

        hmd.send_ch1(&Ch1EventEnvelope::PreAuth(
            PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
                device_info: Some(DeviceInfo {
                    device_id: "PERF-HMD-SN-001".to_owned(),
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

        hmd.send_ch1(&Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(
            Box::new(ConnectToExternalDeviceRequest {
                external_device_info: None,
                connection_type: ConnectionType::Tcp.as_i32(),
                local_address: "127.0.0.1".to_owned(),
                peer_address: "127.0.0.1".to_owned(),
                is_only_km_reverse_control: false,
                hmd_device_info: Some(DeviceInfo {
                    device_id: "PERF-HMD-SN-001".to_owned(),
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

pub(crate) async fn fetch_fresh_gui_snapshot(sock: &std::path::Path) -> DaemonStateView {
    let mut gui = UnixStream::connect(sock)
        .await
        .expect("连接隔离 gui.sock 失败");
    let hs = encode_control_frame(&ControlClientMessage::Handshake(ControlHandshake {
        client_version: IpcVersion::CURRENT,
        initial_log_level: DiagnosticLogLevel::Warn,
    }))
    .unwrap();
    gui.write_all(&hs).await.unwrap();
    let mut buf = BytesMut::with_capacity(16 * 1024);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        while let Some(msg) = try_decode_control_frame::<ControlServerMessage>(&mut buf).unwrap() {
            let state = match msg {
                ControlServerMessage::HandshakeAck(ack) => Some(ack.initial_state),
                ControlServerMessage::StateSnapshot(s) => Some(*s),
                _ => None,
            };
            if let Some(s) = state {
                let _ = gui
                    .write_all(&encode_control_frame(&ControlClientMessage::Detach).unwrap())
                    .await;
                return s;
            }
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "等待 GUI StateSnapshot 超时");
        let n = tokio::time::timeout(rem, gui.read_buf(&mut buf))
            .await
            .expect("读取 gui.sock 超时")
            .unwrap();
        assert!(n > 0, "gui.sock 意外断开");
    }
}
