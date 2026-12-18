//! 双向 PipeWire 音频收发（`Ch 0x03` 固定 `1,920 B` 48kHz 立体声 `s16le`）与
//! 弱网自适应码率（ABR）动态调节单元与端到端集成测试。
//!
//! 隔离红线：
//! - 全程确定性离线可测，零 PipeWire 守护进程依赖，绝不修改宿主机默认声卡/音量/静音状态；
//! - 端到端测试仅使用 `tempfile::tempdir()` 与 `127.0.0.1:0` 临时端口，绝不触碰宿主机进程或 `/run/user/1000/pico-rs`。

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::BytesMut;
use pico_agent::abr::{
    AbrConfig, AbrController, AbrReason, AbrSignalSample, DEFAULT_DESKTOP_ABR_FLOOR_KBPS,
    DEFAULT_VR_ABR_FLOOR_KBPS,
};
use pico_agent::audio::{
    AUDIO_PCM_10MS_BYTES, AudioBridge, AudioError, AudioGateDecision, AudioIoBackend,
    DownlinkAudioPipeline, DownlinkCaptureMode, HmdMetadataAction, HmdRoutePhase, HmdRouteTracker,
    PCM_FRAME_BYTES_10MS, PIPEWIRE_VIRTUAL_SINK_NODE_NAME, PcmFrame10ms, PcmFrameChunker,
    QuitFlushDecision, RestoreFlushTracker, SilenceGate, SilenceGateDecision,
    build_pipewire_48khz_s16le_pod, fill_pcm_from_ring_nonblocking,
};
use pico_agent::capabilities::PhysicalDisplayInfo;
use pico_agent::clipboard::{ClipboardBackend, ClipboardError};
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::media_gate::MediaSessionGate;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};
use pico_agent::tray::{TrayBackend, TrayMenuSnapshot};
use pico_agent::udp_probe::UdpProbeLossWindow;
use pico_agent::video_encoder::compute_constant_qp_for_bitrate;
use pico_agent::wireless_stream::DesktopFrameProvider;

#[path = "common/in_memory_vdisp.rs"]
mod in_memory_vdisp;
use in_memory_vdisp::InMemoryVirtualOutputProvider;
use pico_ipc::control::{
    ActiveStreamingMode, AudioOutputMode, ControlClientMessage, ControlCommand, ControlHandshake,
    ControlServerMessage, DesktopPortalCapabilities, DiagnosticLogLevel, HostCapabilities,
    StreamingSettings, VideoAndMemoryCapabilities, VideoCodecCapability, VideoEncoderBackendKind,
    encode_control_frame, try_decode_control_frame,
};
use pico_ipc::runtime_dir::RuntimePaths;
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
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ApplyConnectPermissionRequest, AudioCodecParam, AudioTrack,
    ChangeDisplayStreamingParamRequest, CloseDisplayRequest, ConnectPeerServiceRequest,
    ConnectToExternalDeviceRequest, ConnectionType, ControlTrack, DEFAULT_APP_VERSION_CODE,
    DEFAULT_APP_VERSION_NAME, DEFAULT_SERVICE_VERSION, DEFAULT_SESSION_NAME,
    DEFAULT_STREAM_FRAMING_MODE, DeviceInfo, DisplayResolution, DisplayStreamingParam,
    PicoConnectAppInfo, ServiceInfo, ServiceType, SessionActionType, SessionParam,
    SetStreamingSessionParamResponse, StartDisplayStreamingRequest, StartSteamVrStreamingRequest,
    StreamFramingParam, TrackDirection, TransportParam, UpdateDesktopStreamingStatisticsEvent,
    VR_EYE_TRACK_LEFT, VR_EYE_TRACK_RIGHT, VideoCodecKind, VideoCodecParam, VideoTrack,
};
use pico_protocol::tracking::{SessionControlEvent, decode_session_control_event};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::oneshot;

struct TestPatternFrameProvider {
    pending_frames: u32,
    tile_rgba: Vec<u8>,
}

impl TestPatternFrameProvider {
    const TILE_SIDE: u32 = 64;

    fn new() -> Self {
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

fn make_tone_pcm(byte_len: usize, sample_val: i16) -> Vec<u8> {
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

fn read_i16_samples(pcm: &[u8]) -> Vec<i16> {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes(*c))
        .collect()
}

// =============================================================================
// 1. 双向音频纯逻辑单测：任意分块 1,920 B 切帧、增益防溢出、静音门控、三模式切换与缓冲清零
// =============================================================================

#[test]
fn pcm_frame_chunker_splits_arbitrary_chunks_into_exact_1920b_frames() {
    let mut chunker = PcmFrameChunker::new();
    let total_bytes = AUDIO_PCM_10MS_BYTES * 5 + 333;
    let source: Vec<u8> = (0..total_bytes).map(|i| (i % 251) as u8).collect();

    // 模拟非对齐/多变 PipeWire quantum 输入（1 B、100 B、512 B、1,024 B、3,000 B、2,048 B）
    let step_sizes = [1usize, 100, 512, 1024, 3000, 2048, 777];
    let mut offset = 0usize;
    let mut step_idx = 0usize;
    let mut emitted = Vec::new();
    while offset < source.len() {
        let len = step_sizes[step_idx % step_sizes.len()].min(source.len() - offset);
        step_idx += 1;
        let frames = chunker.push_and_extract_frames(&source[offset..offset + len]);
        for frame in frames {
            assert_eq!(frame.len(), AUDIO_PCM_10MS_BYTES);
            emitted.push(frame);
        }
        offset += len;
    }

    assert_eq!(emitted.len(), 5);
    assert_eq!(chunker.buffered_len(), 333);
    let reconstructed: Vec<u8> = emitted.into_iter().flatten().collect();
    assert_eq!(reconstructed, &source[..AUDIO_PCM_10MS_BYTES * 5]);

    // 补足尾帧后精确产出第 6 帧且剩余 0 字节
    let pad = vec![0x5Au8; AUDIO_PCM_10MS_BYTES - 333];
    let last = chunker.push_and_extract_frames(&pad);
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].len(), AUDIO_PCM_10MS_BYTES);
    assert_eq!(chunker.buffered_len(), 0);
}

#[test]
fn headset_mic_pcm_passes_through_bit_exact_without_pc_software_gain_and_mutes_at_zero() {
    // M5：官方 Windows 端只在头显侧做硬件麦克风增益（通过 Ch1 audio.micVolume 下发），
    // PC 侧不做任何软件倍增/饱和削波，仅 0% 时兜底全零静音。
    let gate = Arc::new(MediaSessionGate::new());
    let grant = gate.grant();
    let session_gen = grant.generation();
    let rec = RecordingAudioBackend::default();
    let state = Arc::clone(&rec.state);
    let mut bridge = AudioBridge::new(Box::new(rec), Arc::clone(&gate));
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    bridge.set_streaming_active(true, Some(tx));

    let input_samples: [i16; 8] = [0, 1000, -1000, 16_384, -16_384, 25_000, i16::MAX, i16::MIN];
    let mut raw = Vec::with_capacity(AUDIO_PCM_10MS_BYTES);
    while raw.len() < AUDIO_PCM_10MS_BYTES {
        for s in input_samples {
            if raw.len() + 2 <= AUDIO_PCM_10MS_BYTES {
                raw.extend_from_slice(&s.to_le_bytes());
            }
        }
    }

    // 25% / 50% / 100% / 越界 200%：全部位级无损透传，绝不做 0.5x 或 2.0x 软件缩放削波
    for pct in [25u8, 50u8, 100u8, 200u8] {
        state.lock().unwrap().virtual_mic_frames.clear();
        bridge.update_policy_with_volume(AudioOutputMode::Both, true, pct);
        let dec = bridge.ingest_headset_mic_pcm(session_gen, &raw).unwrap();
        assert_eq!(dec, AudioGateDecision::Allowed);
        let st = state.lock().unwrap();
        assert_eq!(st.virtual_mic_frames.len(), 1);
        assert_eq!(
            st.virtual_mic_frames[0], raw,
            "mic_volume_pct={pct} 时 PC 侧应位级无损透传头显麦克风 PCM，不做二次软件增益"
        );
    }

    // 0%：安全静音兜底，严格全零
    state.lock().unwrap().virtual_mic_frames.clear();
    bridge.update_policy_with_volume(AudioOutputMode::Both, true, 0);
    let dec = bridge.ingest_headset_mic_pcm(session_gen, &raw).unwrap();
    assert_eq!(dec, AudioGateDecision::Allowed);
    let st = state.lock().unwrap();
    assert_eq!(st.virtual_mic_frames.len(), 1);
    assert!(
        st.virtual_mic_frames[0].iter().all(|&b| b == 0),
        "mic_volume_pct=0 时应输出全零静音"
    );
}

#[test]
fn silence_gate_suppresses_initial_and_sustained_silence_with_hangover_and_instant_wake() {
    let mut gate = SilenceGate::new(8, 3);
    let silent = make_tone_pcm(AUDIO_PCM_10MS_BYTES, 0);
    let low_noise = make_tone_pcm(AUDIO_PCM_10MS_BYTES, 6);
    let speech = make_tone_pcm(AUDIO_PCM_10MS_BYTES, 1_500);

    // 初始静音与低于门限的极低底噪不外发
    assert_eq!(
        gate.evaluate_frame(&silent),
        SilenceGateDecision::SuppressSilence
    );
    assert_eq!(
        gate.evaluate_frame(&low_noise),
        SilenceGateDecision::SuppressSilence
    );
    assert!(!gate.is_active());

    // 出现有效声音立即零延迟恢复放行
    assert_eq!(gate.evaluate_frame(&speech), SilenceGateDecision::Send);
    assert!(gate.is_active());

    // 进入静音后保持 3 帧尾音防止字尾截断爆音，第 4 帧起暂停发包
    assert_eq!(gate.evaluate_frame(&silent), SilenceGateDecision::Send);
    assert_eq!(gate.evaluate_frame(&silent), SilenceGateDecision::Send);
    assert_eq!(gate.evaluate_frame(&silent), SilenceGateDecision::Send);
    assert!(!gate.is_active());
    assert_eq!(
        gate.evaluate_frame(&silent),
        SilenceGateDecision::SuppressSilence
    );
    assert_eq!(
        gate.evaluate_frame(&silent),
        SilenceGateDecision::SuppressSilence
    );

    // 再次出现声音立刻无缝恢复
    assert_eq!(gate.evaluate_frame(&speech), SilenceGateDecision::Send);
    assert!(gate.is_active());
}

#[derive(Debug, Default)]
struct RecordingAudioState {
    downlink_modes: Vec<DownlinkCaptureMode>,
    active_downlink_tx: Option<tokio::sync::mpsc::Sender<PcmFrame10ms>>,
    virtual_mic_configs: Vec<(bool, bool)>,
    virtual_mic_frames: Vec<Vec<u8>>,
    virtual_mic_flushes: usize,
    stop_streams_calls: usize,
}

#[derive(Debug, Clone, Default)]
struct RecordingAudioBackend {
    state: Arc<Mutex<RecordingAudioState>>,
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

#[test]
fn audio_bridge_enforces_three_output_modes_mic_gain_and_buffer_flush_on_disable_or_stop() {
    let pod = build_pipewire_48khz_s16le_pod().unwrap();
    assert!(!pod.is_empty());

    let gate = Arc::new(MediaSessionGate::new());
    let rec = RecordingAudioBackend::default();
    let state = Arc::clone(&rec.state);
    let mut bridge = AudioBridge::new(Box::new(rec), Arc::clone(&gate));

    // 未授权时启动串流必须被拦截，绝不触发采集或虚拟麦克风
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    bridge.set_streaming_active(true, Some(tx.clone()));
    assert!(!bridge.is_streaming_active());
    assert_eq!(
        bridge.downlink_capture_mode(),
        DownlinkCaptureMode::Disabled
    );

    // 授权后激活串流（默认 Both + mic=true + vol=50）
    let grant = gate.grant();
    let session_gen = grant.generation();
    bridge.set_streaming_active(true, Some(tx));
    assert!(bridge.is_streaming_active());
    assert_eq!(
        bridge.downlink_capture_mode(),
        DownlinkCaptureMode::MonitorDefaultSink
    );
    assert_eq!(
        state.lock().unwrap().downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::MonitorDefaultSink)
    );
    assert_eq!(
        state.lock().unwrap().virtual_mic_configs.last().copied(),
        Some((true, false))
    );

    // Both 模式：非静音帧精确按 1,920 B 放行
    let loud = make_tone_pcm(AUDIO_PCM_10MS_BYTES * 2, 1_200);
    let out_both = bridge.process_pc_downlink_capture(session_gen, &loud);
    assert_eq!(out_both.len(), 2);
    assert!(out_both.iter().all(|f| f.len() == AUDIO_PCM_10MS_BYTES));

    // 切至仅电脑发声（Pc）：暂停采集下发且不向头显发包
    bridge.update_policy_with_volume(AudioOutputMode::Pc, true, 50);
    assert_eq!(
        bridge.downlink_capture_mode(),
        DownlinkCaptureMode::Disabled
    );
    assert_eq!(
        state.lock().unwrap().downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::Disabled)
    );
    assert!(
        bridge
            .process_pc_downlink_capture(session_gen, &loud)
            .is_empty()
    );

    // 切至仅头戴发声（Hmd）：切换为临时虚拟 Audio/Sink 采集模式，正常产出 1,920 B 帧
    bridge.update_policy_with_volume(AudioOutputMode::Hmd, true, 100);
    assert_eq!(
        bridge.downlink_capture_mode(),
        DownlinkCaptureMode::IsolatedVirtualSink
    );
    assert_eq!(
        state.lock().unwrap().downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::IsolatedVirtualSink)
    );
    let out_hmd = bridge.process_pc_downlink_capture(session_gen, &loud);
    assert_eq!(out_hmd.len(), 2);

    // 上行头显麦克风（100% 音量由头显侧控制，PC 侧原样无损透传至虚拟麦克风，绝不二次 2.0x 削波）
    let mic_in = make_tone_pcm(AUDIO_PCM_10MS_BYTES, 20_000);
    let dec = bridge.ingest_headset_mic_pcm(session_gen, &mic_in).unwrap();
    assert_eq!(dec, AudioGateDecision::Allowed);
    assert_eq!(
        bridge.stats().headset_mic_buffered_bytes,
        AUDIO_PCM_10MS_BYTES
    );
    {
        let st = state.lock().unwrap();
        assert_eq!(st.virtual_mic_frames.len(), 1);
        let samples = read_i16_samples(&st.virtual_mic_frames[0]);
        assert!(samples.iter().all(|&s| s == 20_000));
    }

    // 关闭「一体机麦克风」开关：立即清空环形缓冲与虚拟麦克风缓冲并静音，后续帧被拦截
    bridge.update_policy_with_volume(AudioOutputMode::Hmd, false, 100);
    assert_eq!(bridge.stats().headset_mic_buffered_bytes, 0);
    {
        let st = state.lock().unwrap();
        assert!(st.virtual_mic_flushes >= 1);
        assert!(st.virtual_mic_frames.is_empty());
        assert_eq!(st.virtual_mic_configs.last().copied(), Some((true, true)));
    }
    assert_eq!(
        bridge.ingest_headset_mic_pcm(session_gen, &mic_in).unwrap(),
        AudioGateDecision::BlockedByPolicy
    );

    // 重新开麦后调用 stop_all / 断连：立即清空缓冲并停用全部流，撤销授权后拒收旧帧
    bridge.update_policy_with_volume(AudioOutputMode::Both, true, 50);
    assert_eq!(
        bridge.ingest_headset_mic_pcm(session_gen, &mic_in).unwrap(),
        AudioGateDecision::Allowed
    );
    drop(grant);
    bridge.stop_all();
    assert_eq!(bridge.stats().headset_mic_buffered_bytes, 0);
    assert_eq!(
        state.lock().unwrap().downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::Disabled)
    );
    assert_eq!(
        state.lock().unwrap().virtual_mic_configs.last().copied(),
        Some((false, true))
    );
    assert_eq!(
        bridge.ingest_headset_mic_pcm(session_gen, &mic_in).unwrap(),
        AudioGateDecision::BlockedUnauthorized
    );
}

#[test]
fn downlink_audio_pipeline_tracks_silence_and_mode_stats() {
    let mut pipe = DownlinkAudioPipeline::new();
    let loud = make_tone_pcm(AUDIO_PCM_10MS_BYTES, 900);
    let silent = make_tone_pcm(AUDIO_PCM_10MS_BYTES * 30, 0);

    // 空闲态不产出
    assert!(pipe.process_captured_pcm(&loud).is_empty());
    pipe.set_streaming_active(true);
    pipe.set_output_mode(AudioOutputMode::Both);
    assert_eq!(pipe.process_captured_pcm(&loud).len(), 1);

    // 30 帧连续静音中仅前 20 帧（尾音保持窗口）下发，后 10 帧被静音抑制
    let tail = pipe.process_captured_pcm(&silent);
    assert_eq!(tail.len(), 20);
    assert_eq!(pipe.stats().suppressed_silence_frames, 10);
}

// =============================================================================
// 2. ABR 控制器与滑动丢包窗口纯逻辑单测
// =============================================================================

#[test]
fn udp_probe_loss_window_recovers_after_early_burst_loss() {
    let mut win = UdpProbeLossWindow::new(8);
    win.reset(0);

    // 早期丢掉 seq=2,3,4（仅收到 seq=1,5 -> 累计 3/5=60% 丢包；窗口 seq 1..5 内 3/4=75% 丢包）
    let (cum1, w1) = win.record(1, 1);
    assert_eq!(cum1, 0.0);
    assert_eq!(w1, 0.0);
    let (cum2, w2) = win.record(5, 2);
    assert!((cum2 - 0.6).abs() < 1e-5);
    assert!((w2 - 0.75).abs() < 1e-5);

    // 后续连续 10 个探针 0 丢包：累计丢包仍 > 0，但滑动窗口丢包率平滑回落至 0.0
    let mut rx = 2u32;
    let mut last_cum = 0.0;
    let mut last_win = 1.0;
    for seq in 6..=15 {
        rx += 1;
        let (c, w) = win.record(seq, rx);
        last_cum = c;
        last_win = w;
    }
    assert!(last_cum > 0.15, "cumulative loss should remain > 0");
    assert!(
        last_win.abs() < 1e-6,
        "window loss should recover to 0.0, got {last_win}"
    );
}

#[test]
fn abr_controller_reacts_to_loss_rtt_backpressure_cooldown_floor_recovery_and_toggle() {
    // 1) 丢包触发降码率 + 冷却防抖 + 最低码率下限保护
    let mut abr = AbrController::new(true, 60_000, AbrConfig::for_vr());
    assert!(!abr.is_active());
    assert_eq!(abr.target_kbps(), 60_000);
    assert_eq!(abr.floor_kbps(), 12_000); // max(8_000, 60_000 * 0.20)

    // 建立基线 RTT = 4 ms
    let base = abr.evaluate(AbrSignalSample {
        now_ms: 1_000,
        rtt_us: Some(4_000),
        window_loss_ratio: 0.0,
        queue_depth: 0,
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 0,
    });
    assert!(!base.active);
    assert!(!base.changed);
    assert_eq!(base.baseline_rtt_us, Some(4_000));

    // 轻度丢包 2% -> 平滑下降 15%（60_000 -> 51_000）
    let d1 = abr.evaluate(AbrSignalSample {
        now_ms: 2_000,
        rtt_us: Some(5_000),
        window_loss_ratio: 0.02,
        queue_depth: 0,
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 0,
    });
    assert!(d1.active);
    assert!(d1.changed);
    assert_eq!(d1.reason, AbrReason::DecreasedLoss);
    assert_eq!(d1.target_bitrate_kbps, 51_000);

    // 冷却窗口内（+300 ms < 1,000 ms）再次严重丢包不得连续锯齿下跌
    let cooldown = abr.evaluate(AbrSignalSample {
        now_ms: 2_300,
        rtt_us: Some(5_000),
        window_loss_ratio: 0.10,
        queue_depth: 0,
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 0,
    });
    assert_eq!(cooldown.reason, AbrReason::CooldownHold);
    assert!(!cooldown.changed);
    assert_eq!(cooldown.target_bitrate_kbps, 51_000);

    // 冷却结束后持续重度拥塞，最低钳制在 floor_kbps = 12_000，不跌穿
    let mut t = 3_500u64;
    for _ in 0..10 {
        let _ = abr.evaluate(AbrSignalSample {
            now_ms: t,
            rtt_us: Some(60_000),
            window_loss_ratio: 0.12,
            queue_depth: 400,
            queue_capacity: 512,
            queue_dropped_delta: 2,
            queue_wait_ms: 40,
        });
        t += 1_200;
    }
    assert_eq!(abr.target_kbps(), 12_000);
    assert!(abr.is_active());

    // 2) 链路恢复稳定：观察期内保持，观察期满后渐进探测回升直至用户上限（60_000）
    let hold = abr.evaluate(AbrSignalSample {
        now_ms: t,
        rtt_us: Some(4_000),
        window_loss_ratio: 0.0,
        queue_depth: 0,
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 0,
    });
    assert_eq!(hold.reason, AbrReason::HoldingClean);
    assert_eq!(hold.target_bitrate_kbps, 12_000);

    let mut recovered_steps = 0u32;
    let mut now = t + 1_000;
    while abr.target_kbps() < 60_000 && now < t + 60_000 {
        let prev = abr.target_kbps();
        let d = abr.evaluate(AbrSignalSample {
            now_ms: now,
            rtt_us: Some(4_000),
            window_loss_ratio: 0.0,
            queue_depth: 0,
            queue_capacity: 512,
            queue_dropped_delta: 0,
            queue_wait_ms: 0,
        });
        if d.changed {
            assert_eq!(d.reason, AbrReason::Recovering);
            assert!(d.target_bitrate_kbps > prev);
            recovered_steps += 1;
        }
        now += 1_000;
    }
    assert!(recovered_steps >= 5, "recovery should step gradually");
    assert_eq!(abr.target_kbps(), 60_000);
    assert!(!abr.is_active());

    // 3) 单独 RTT 飙升触发降码率
    let rtt_drop = abr.evaluate(AbrSignalSample {
        now_ms: now + 2_000,
        rtt_us: Some(50_000), // +46 ms > 40 ms severe
        window_loss_ratio: 0.0,
        queue_depth: 0,
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 0,
    });
    assert_eq!(rtt_drop.reason, AbrReason::DecreasedRtt);
    assert!(rtt_drop.target_bitrate_kbps < 60_000);
    assert!(rtt_drop.active);

    // 4) 单独发送队列背压触发降码率
    let bp_drop = abr.evaluate(AbrSignalSample {
        now_ms: now + 4_000,
        rtt_us: Some(4_000),
        window_loss_ratio: 0.0,
        queue_depth: 220, // 43% > 35% mild
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 15,
    });
    assert_eq!(bp_drop.reason, AbrReason::DecreasedBackpressure);
    assert!(bp_drop.target_bitrate_kbps < rtt_drop.target_bitrate_kbps);

    // 5) 组合信号（轻度丢包 + 轻度队列背压）升级为组合降码率
    let combo = abr.evaluate(AbrSignalSample {
        now_ms: now + 6_000,
        rtt_us: Some(4_000),
        window_loss_ratio: 0.02,
        queue_depth: 200,
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 12,
    });
    assert_eq!(combo.reason, AbrReason::DecreasedCombined);
    assert!(combo.target_bitrate_kbps < bp_drop.target_bitrate_kbps);

    // 6) 中途下调码率上限立即钳制；关闭「自动码率」立即恢复到上限并置 active = false
    let clamped = abr.set_ceiling_kbps(20_000);
    assert_eq!(clamped.ceiling_bitrate_kbps, 20_000);
    assert!(clamped.target_bitrate_kbps <= 20_000);

    let disabled = abr.set_enabled(false);
    assert!(!disabled.active);
    assert_eq!(disabled.reason, AbrReason::Disabled);
    assert_eq!(disabled.target_bitrate_kbps, 20_000);

    // 关闭状态下即使发生重度拥塞也不降码率
    let ignored = abr.evaluate(AbrSignalSample {
        now_ms: now + 8_000,
        rtt_us: Some(120_000),
        window_loss_ratio: 0.25,
        queue_depth: 500,
        queue_capacity: 512,
        queue_dropped_delta: 10,
        queue_wait_ms: 50,
    });
    assert!(!ignored.active);
    assert!(!ignored.changed);
    assert_eq!(ignored.target_bitrate_kbps, 20_000);

    // Desktop 配置下限检查
    let desktop_abr = AbrController::new(true, 10_000, AbrConfig::for_desktop());
    assert_eq!(desktop_abr.floor_kbps(), DEFAULT_DESKTOP_ABR_FLOOR_KBPS);
    let vr_low_abr = AbrController::new(true, 20_000, AbrConfig::for_vr());
    assert_eq!(vr_low_abr.floor_kbps(), DEFAULT_VR_ABR_FLOOR_KBPS);
}

// =============================================================================
// 3. 端到端集成测试：Mock 头显 TCP 双向 Ch 0x03 音频收发 + ABR autoRatePanel & Telemetry
// =============================================================================

#[derive(Debug, Default)]
struct NullClipboard;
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
struct NullTray;
impl TrayBackend for NullTray {
    fn is_host_registered(&self) -> bool {
        false
    }
    fn update_menu(&mut self, _snapshot: &TrayMenuSnapshot) {}
}

async fn send_mux_frame(stream: &mut TcpStream, ch: u8, payload: &[u8]) {
    let bytes = encode_mux_frame_bytes(ch, payload).unwrap();
    stream.write_all(&bytes).await.unwrap();
}

async fn read_mux_frame(stream: &mut TcpStream, buf: &mut BytesMut, timeout: Duration) -> MuxFrame {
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

async fn handshake_and_authorize_mock_headset(tcp_addr: SocketAddr) -> (TcpStream, BytesMut) {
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

async fn send_gui_command(gui_sock: &std::path::Path, cmd: ControlCommand) {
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

#[tokio::test]
async fn e2e_bidirectional_ch03_audio_and_abr_autoratepanel_and_telemetry() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("run"));
    let cfg_path = tmp.path().join("config.json");

    let audio_backend = RecordingAudioBackend::default();
    let audio_state = Arc::clone(&audio_backend.state);

    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.config_file_path = Some(cfg_path);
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
    cfg.async_capability_probe = false;
    cfg.host_capabilities_override = Some(HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            vulkan_external_memory_dma_buf: true,
            vulkan_external_memory_opaque_fd: true,
            vulkan_external_semaphore_fd: true,
        },
        desktop_portal: DesktopPortalCapabilities {
            pipewire_audio: true,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    });
    cfg.desktop_frame_provider_factory = Some(Arc::new(|_gpu, _w, _h| {
        Ok(Box::new(TestPatternFrameProvider::new()))
    }));
    cfg.virtual_display_provider = Some(Arc::new(InMemoryVirtualOutputProvider::new()));
    cfg.gui_launch_spec = GuiLaunchSpec::default();
    cfg.ch0_keepalive_interval = Duration::from_secs(60);
    cfg.swapchain_alloc_mode = SwapchainAllocMode::default();
    cfg.frame_consume_mode = FrameConsumeMode::Immediate;
    cfg.clipboard_backend = Some(Box::new(NullClipboard));
    cfg.audio_backend = Some(Box::new(audio_backend));
    cfg.tray_backend = Some(Box::new(NullTray));
    cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo {
        display_id: "disp_1".to_owned(),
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
    cfg.shm_name = "pico-audio-abr-e2e".to_owned();

    let runtime = start_agent_runtime(cfg).await.unwrap();
    let (mut tcp, mut rx_buf) = handshake_and_authorize_mock_headset(runtime.main_tcp_addr).await;

    // 1) 头显发起桌面串流并协商音频下行通道 ch=0x03、控制通道 ch=0x06
    let start_desktop = Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingRequest(
        StartDisplayStreamingRequest {
            request_id: "reqDsk01".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "disp_1".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 40_000,
                ..Default::default()
            }],
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &start_desktop).unwrap())
        .await
        .unwrap();

    let session_req = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req))) =
                decode_ch1_event(&frame.payload)
        {
            break *req;
        }
    };
    let req_sp = session_req.session_param.unwrap();
    let speaker_tid = req_sp.audio_tracks[0].track_id.clone();
    let mic_tid = req_sp.audio_tracks[1].track_id.clone();
    let ctrl_tid = req_sp.control_track.as_ref().unwrap().track_id.clone();
    let vid_tid = req_sp.video_tracks[0].track_id.clone();

    let hmd_resp = Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamResponse(
        Box::new(SetStreamingSessionParamResponse {
            request_id: session_req.request_id,
            action_type: SessionActionType::Desktop.as_i32(),
            session_param: Some(SessionParam {
                session_id: req_sp.session_id.clone(),
                session_name: DEFAULT_SESSION_NAME.to_owned(),
                audio_tracks: vec![
                    AudioTrack {
                        track_id: speaker_tid,
                        codec_param: Some(AudioCodecParam::default_pcm_48k_stereo()),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 3, // 头显协商下行音频通道 Ch 0x03
                        }),
                        framing: Some(StreamFramingParam {
                            mode: DEFAULT_STREAM_FRAMING_MODE,
                        }),
                    },
                    AudioTrack {
                        track_id: mic_tid,
                        codec_param: Some(AudioCodecParam::default_pcm_48k_stereo()),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Send.as_i32(),
                            channel_id: 4,
                        }),
                        framing: Some(StreamFramingParam {
                            mode: DEFAULT_STREAM_FRAMING_MODE,
                        }),
                    },
                ],
                video_tracks: vec![VideoTrack {
                    track_id: vid_tid,
                    display_or_eye_name: "disp_1".to_owned(),
                    codec_param: Some(VideoCodecParam {
                        codec: VideoCodecKind::Hevc.as_i32(),
                        coded_width: 1920,
                        coded_height: 1088,
                        bitrate_kbps: 40_000,
                        frame_rate: 60,
                        ..Default::default()
                    }),
                    transport: Some(TransportParam {
                        connection_type: ConnectionType::Tcp.as_i32(),
                        direction: TrackDirection::Recv.as_i32(),
                        channel_id: 5,
                    }),
                    framing: Some(StreamFramingParam {
                        mode: DEFAULT_STREAM_FRAMING_MODE,
                    }),
                    src_width: 1920,
                    src_height: 1080,
                    display_width: 1920,
                    display_height: 1080,
                }],
                control_track: Some(ControlTrack {
                    track_id: ctrl_tid,
                    transport: Some(TransportParam {
                        connection_type: ConnectionType::Tcp.as_i32(),
                        direction: TrackDirection::Duplex.as_i32(),
                        channel_id: 6, // 头显协商 ControlTrack Ch 0x06
                    }),
                }),
                udp_probe: None,
            }),
        }),
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &hmd_resp).unwrap())
        .await
        .unwrap();

    // 等待后端绑定音频下行通道并拉起 PipeWire 采集/虚拟麦克风
    tokio::time::sleep(Duration::from_millis(80)).await;
    {
        let st = audio_state.lock().unwrap();
        assert_eq!(
            st.downlink_modes.last().copied(),
            Some(DownlinkCaptureMode::MonitorDefaultSink)
        );
        assert_eq!(st.virtual_mic_configs.last().copied(), Some((true, false)));
    }

    // 2) 下行音频：推入非对齐两段（2,500 B + 1,340 B = 3,840 B），验证头显在 Ch 0x03 收到精确 2 帧 1,920 B 裸 PCM
    let full_downlink = make_tone_pcm(AUDIO_PCM_10MS_BYTES * 2, 2_400);
    let (r1_tx, r1_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: full_downlink[..2_500].to_vec(),
            reply: r1_tx,
        })
        .await
        .unwrap();
    assert_eq!(r1_rx.await.unwrap(), 1);

    let (r2_tx, r2_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: full_downlink[2_500..].to_vec(),
            reply: r2_tx,
        })
        .await
        .unwrap();
    assert_eq!(r2_rx.await.unwrap(), 1);

    let mut received_audio = Vec::new();
    while received_audio.len() < 2 {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == 0x03 {
            assert_eq!(frame.payload.len(), AUDIO_PCM_10MS_BYTES);
            received_audio.push(frame.payload.to_vec());
        }
    }
    assert_eq!(received_audio[0], &full_downlink[..AUDIO_PCM_10MS_BYTES]);
    assert_eq!(received_audio[1], &full_downlink[AUDIO_PCM_10MS_BYTES..]);

    // 3) 经 GUI IPC 切为「仅电脑发声」+ 100% 麦克风音量，验证下行立即停发，上行麦克风按 2.0x 饱和增益写入虚拟麦克风
    let mut settings = StreamingSettings {
        audio_output: AudioOutputMode::Pc,
        audio_mic_enabled: true,
        audio_mic_volume_pct: 100,
        ..StreamingSettings::default()
    };
    send_gui_command(
        &runtime_paths.gui_socket(),
        ControlCommand::UpdateStreamingSettings(settings.clone()),
    )
    .await;

    let (r3_tx, r3_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: full_downlink.clone(),
            reply: r3_tx,
        })
        .await
        .unwrap();
    assert_eq!(r3_rx.await.unwrap(), 0);
    assert_eq!(
        audio_state.lock().unwrap().downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::Disabled)
    );

    // 头显发送 1,920 B 麦克风 PCM 到 Ch 0x03（M5：100% 音量由头显端生效，PC 侧位级无损透传，绝不 2.0x 削波）
    let hmd_mic_pcm = make_tone_pcm(AUDIO_PCM_10MS_BYTES, 20_000);
    send_mux_frame(&mut tcp, 0x03, &hmd_mic_pcm).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    {
        let st = audio_state.lock().unwrap();
        assert_eq!(st.virtual_mic_frames.len(), 1);
        assert_eq!(st.virtual_mic_frames[0].len(), AUDIO_PCM_10MS_BYTES);
        assert!(
            read_i16_samples(&st.virtual_mic_frames[0])
                .iter()
                .all(|&s| s == 20_000)
        );
    }

    // 4) L3：验证桌面模式下即使 game_auto_bitrate=true，ABR 也固定禁用（对齐官方 AbrSessionRuntime），
    //    不降桌面码率且绝不向 ControlTrack 发送 autoRatePanel，仅上报桌面 qosRatio 遥测。
    let stat_ev = Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDesktopStreamingStatistics(
        UpdateDesktopStreamingStatisticsEvent {
            total_rx_bitrate_kbps: 30_000,
            fps: 60,
            ..Default::default()
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &stat_ev).unwrap())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 注入重度丢包：桌面模式下 ABR 必须保持禁用，码率维持原上限 40_000 kbps
    let (abr_tx, abr_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::EvaluateAbrSample {
            sample: AbrSignalSample {
                now_ms: 10_000,
                rtt_us: Some(6_000),
                window_loss_ratio: 0.08,
                queue_depth: 0,
                queue_capacity: 512,
                queue_dropped_delta: 0,
                queue_wait_ms: 0,
            },
            reply: abr_tx,
        })
        .await
        .unwrap();
    let dec = abr_rx.await.unwrap();
    assert!(!dec.active, "Desktop mode must keep ABR disabled");
    assert_eq!(dec.target_bitrate_kbps, 40_000);

    // 核验 StreamingTelemetryView 实时同步
    let view = runtime.state_rx.borrow().clone();
    assert!(!view.streaming_telemetry.abr_active);
    assert_eq!(view.streaming_telemetry.target_bitrate_kbps, 40_000);
    assert_eq!(view.streaming_telemetry.abr_ceiling_bitrate_kbps, 40_000);

    // 桌面模式下触发 EmitAutoRatePanelNow：仅按桌面 kbps 上限更新本地 StreamingTelemetryView，
    // 绝不向 ControlTrack Ch 0x06 发送 ChangeConfigEvent(autoRatePanel)（头显桌面模式会报 undefined event）。
    runtime
        .control_tx
        .send(RuntimeControlCommand::EmitAutoRatePanelNow)
        .await
        .unwrap();
    let (desk_bar_tx, desk_bar_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::QueryDesktopWorkerBitrates(
            desk_bar_tx,
        ))
        .await
        .unwrap();
    let _ = desk_bar_rx.await.unwrap();

    let desk_panel_view = runtime.state_rx.borrow().clone();
    assert!(!desk_panel_view.streaming_telemetry.abr_active);
    assert_eq!(
        desk_panel_view.streaming_telemetry.target_bitrate_kbps,
        40_000
    );
    assert!(
        (desk_panel_view.streaming_telemetry.abr_qos_ratio - 0.75).abs() < 1e-6,
        "desktop qosRatio must divide by desktop ceiling_kbps (30000 / 40000 = 0.75), got {}",
        desk_panel_view.streaming_telemetry.abr_qos_ratio
    );
    let desk_ctrl_wait = tokio::time::timeout(Duration::from_millis(120), async {
        loop {
            let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(1)).await;
            if frame.channel == 6
                && let Ok(SessionControlEvent::ChangeConfig(cfg_ev)) =
                    decode_session_control_event(&frame.payload)
                && cfg_ev.config_json_string.contains("autoRatePanel")
            {
                return true;
            }
        }
    })
    .await;
    assert!(
        desk_ctrl_wait.is_err(),
        "Desktop mode MUST NOT emit ChangeConfigEvent(autoRatePanel) on ControlTrack"
    );

    // 5) 串流中途关闭「自动码率」开关，验证立即恢复上限且本地遥测 abr_active 归 false
    settings.game_auto_bitrate = false;
    send_gui_command(
        &runtime_paths.gui_socket(),
        ControlCommand::UpdateStreamingSettings(settings.clone()),
    )
    .await;
    let restored_view = runtime.state_rx.borrow().clone();
    assert!(!restored_view.streaming_telemetry.abr_active);
    assert_eq!(
        restored_view.streaming_telemetry.target_bitrate_kbps,
        40_000
    );

    runtime
        .control_tx
        .send(RuntimeControlCommand::EmitAutoRatePanelNow)
        .await
        .unwrap();
    let (desk_off_tx, desk_off_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::QueryDesktopWorkerBitrates(
            desk_off_tx,
        ))
        .await
        .unwrap();
    let _ = desk_off_rx.await.unwrap();
    assert!(!runtime.state_rx.borrow().streaming_telemetry.abr_active);

    // 6) 切换至 VR 串流并开启 ABR，验证 VR 模式同样具备 ABR 降码率与动态码率上限变更
    settings.game_auto_bitrate = true;
    settings.audio_output = AudioOutputMode::Hmd;
    send_gui_command(
        &runtime_paths.gui_socket(),
        ControlCommand::UpdateStreamingSettings(settings),
    )
    .await;

    let start_vr = Ch1EventEnvelope::Auth(AuthCh1Event::StartSteamVrStreamingRequest(
        StartSteamVrStreamingRequest {
            request_id: "reqVr001".to_owned(),
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &start_vr).unwrap())
        .await
        .unwrap();
    let vr_req = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req))) =
                decode_ch1_event(&frame.payload)
            && req.action_type == SessionActionType::SteamVr.as_i32()
        {
            break *req;
        }
    };
    let vr_sp = vr_req.session_param.unwrap();
    let vr_resp = Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
        SetStreamingSessionParamResponse {
            request_id: vr_req.request_id,
            action_type: SessionActionType::SteamVr.as_i32(),
            session_param: Some(SessionParam {
                session_id: vr_sp.session_id,
                session_name: DEFAULT_SESSION_NAME.to_owned(),
                audio_tracks: vec![AudioTrack {
                    track_id: vr_sp.audio_tracks[0].track_id.clone(),
                    codec_param: Some(AudioCodecParam::default_pcm_48k_stereo()),
                    transport: Some(TransportParam {
                        connection_type: ConnectionType::Tcp.as_i32(),
                        direction: TrackDirection::Recv.as_i32(),
                        channel_id: 3,
                    }),
                    framing: Some(StreamFramingParam {
                        mode: DEFAULT_STREAM_FRAMING_MODE,
                    }),
                }],
                video_tracks: vec![
                    VideoTrack {
                        track_id: vr_sp.video_tracks[0].track_id.clone(),
                        display_or_eye_name: VR_EYE_TRACK_LEFT.to_owned(),
                        codec_param: None,
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 5,
                        }),
                        framing: None,
                        src_width: 1920,
                        src_height: 1920,
                        display_width: 1920,
                        display_height: 1920,
                    },
                    VideoTrack {
                        track_id: vr_sp.video_tracks[1].track_id.clone(),
                        display_or_eye_name: VR_EYE_TRACK_RIGHT.to_owned(),
                        codec_param: None,
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 7,
                        }),
                        framing: None,
                        src_width: 1920,
                        src_height: 1920,
                        display_width: 1920,
                        display_height: 1920,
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
    )));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &vr_resp).unwrap())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    assert_eq!(
        audio_state.lock().unwrap().downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::IsolatedVirtualSink)
    );
    let vr_view_before = runtime.state_rx.borrow().clone();
    assert_eq!(
        vr_view_before.streaming_telemetry.mode,
        ActiveStreamingMode::VrStereo
    );
    let vr_ceiling = vr_view_before.streaming_telemetry.abr_ceiling_bitrate_kbps;
    assert_eq!(vr_ceiling, 61_440);

    // VR 弱网发送队列丢帧背压触发降码率
    let (vr_abr_tx, vr_abr_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::EvaluateAbrSample {
            sample: AbrSignalSample {
                now_ms: 20_000,
                rtt_us: Some(5_000),
                window_loss_ratio: 0.0,
                queue_depth: 420,
                queue_capacity: 512,
                queue_dropped_delta: 3,
                queue_wait_ms: 50,
            },
            reply: vr_abr_tx,
        })
        .await
        .unwrap();
    let vr_dec = vr_abr_rx.await.unwrap();
    assert!(vr_dec.active);
    assert!(vr_dec.changed);
    assert!(vr_dec.target_bitrate_kbps < vr_ceiling);

    // L3：VR 模式下 ABR 改变目标码率后立即主动向 ControlTrack Ch 0x06 推送 autoRatePanel（无需等待 1Hz 定时）
    let vr_panel_json = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == 6
            && let Ok(SessionControlEvent::ChangeConfig(cfg_ev)) =
                decode_session_control_event(&frame.payload)
        {
            let v: serde_json::Value = serde_json::from_str(&cfg_ev.config_json_string).unwrap();
            if v.get("autoRatePanel").is_some() {
                break v;
            }
        }
    };
    assert_eq!(vr_panel_json["autoRatePanel"]["active"], true);
    assert_eq!(
        vr_panel_json["autoRatePanel"]["targetKbps"],
        vr_dec.target_bitrate_kbps
    );
    assert!(
        (vr_panel_json["autoRatePanel"]["qosRatio"].as_f64().unwrap() - 0.5).abs() < 1e-6,
        "expected VR qosRatio = 30000 / 60000 = 0.5, got {}",
        vr_panel_json["autoRatePanel"]["qosRatio"]
    );

    // 优雅停服并验证全部音频资源自动销毁清理
    runtime.shutdown().await;
    let final_audio = audio_state.lock().unwrap();
    assert_eq!(
        final_audio.downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::Disabled)
    );
    assert_eq!(
        final_audio.virtual_mic_configs.last().copied(),
        Some((false, true))
    );
    assert!(final_audio.stop_streams_calls >= 1);
}

// =============================================================================
// 4. Reviewer R1 专项回归测试（P1-1 ~ P1-4, P2-2）
// =============================================================================

#[test]
fn hmd_routing_state_machine_handles_delayed_bind_fast_restore_external_override_and_quit_sync() {
    let speaker_json = r#"{"name":"alsa_output.pci-speaker"}"#;
    let headphone_json = r#"{"name":"bluez_output.headphones"}"#;
    let virtual_sink_json = format!(r#"{{"name":"{PIPEWIRE_VIRTUAL_SINK_NODE_NAME}"}}"#);

    // 场景 A：default metadata 延迟绑定 — 虚拟 Sink 预热定时器先到期时不能静默放弃，
    // 须保留 PendingBind，待 metadata 绑定并完成初始 core.sync 后立即补切。
    let mut tracker = HmdRouteTracker::new();
    tracker.on_enter_hmd_mode();
    assert_eq!(tracker.phase(), &HmdRoutePhase::PendingBind);
    assert_eq!(tracker.on_virtual_sink_ready(true), HmdMetadataAction::None);
    assert_eq!(tracker.phase(), &HmdRoutePhase::PendingBind);

    tracker.on_metadata_bound();
    assert!(tracker.is_metadata_bound());
    assert!(!tracker.is_initial_sink_synced());
    tracker.on_default_sink_property(Some(speaker_json));
    assert_eq!(tracker.phase(), &HmdRoutePhase::PendingBind);

    let apply_action = tracker.on_metadata_initial_sync_done(true);
    assert_eq!(
        apply_action,
        HmdMetadataAction::SetVirtualSink(virtual_sink_json.clone())
    );
    assert_eq!(
        tracker.phase(),
        &HmdRoutePhase::Requested {
            saved_sink: Some(speaker_json.to_owned())
        }
    );

    // 场景 B：在服务端确认 pico-headset-audio 之前收到延迟到达的旧 default.audio.sink 回推，
    // 绝不能误判为用户手动改回（不得切为 ExternallyOverridden，也不得破坏 saved_sink）。
    tracker.on_default_sink_property(Some(speaker_json));
    assert_eq!(
        tracker.phase(),
        &HmdRoutePhase::Requested {
            saved_sink: Some(speaker_json.to_owned())
        }
    );

    // 场景 C：处于 Requested（尚未收到服务端确认）时快速切模式或断连，restore_if_routed 必须恢复 saved_sink。
    assert_eq!(
        tracker.restore_if_routed(),
        HmdMetadataAction::RestoreSink(Some(speaker_json.to_owned()))
    );
    assert_eq!(tracker.phase(), &HmdRoutePhase::Idle);

    // 场景 D：进入 Confirmed 之后用户主动切到外部新设备，转入 ExternallyOverridden 且退出时不覆盖用户新选择。
    tracker.on_enter_hmd_mode();
    assert_eq!(
        tracker.on_virtual_sink_ready(true),
        HmdMetadataAction::SetVirtualSink(virtual_sink_json.clone())
    );
    tracker.on_default_sink_property(Some(&virtual_sink_json));
    assert_eq!(
        tracker.phase(),
        &HmdRoutePhase::Confirmed {
            saved_sink: Some(speaker_json.to_owned())
        }
    );
    tracker.on_default_sink_property(Some(headphone_json));
    assert_eq!(tracker.phase(), &HmdRoutePhase::ExternallyOverridden);
    assert_eq!(tracker.restore_if_routed(), HmdMetadataAction::None);
    assert_eq!(tracker.last_external_default_sink(), Some(headphone_json));

    // 下次重新进入 Hmd 模式时应捕获用户新选的 headphone_json 作为 saved_sink。
    tracker.on_enter_hmd_mode();
    assert_eq!(
        tracker.on_virtual_sink_ready(true),
        HmdMetadataAction::SetVirtualSink(virtual_sink_json)
    );
    assert_eq!(
        tracker.phase(),
        &HmdRoutePhase::Requested {
            saved_sink: Some(headphone_json.to_owned())
        }
    );
    assert_eq!(
        tracker.restore_if_routed(),
        HmdMetadataAction::RestoreSink(Some(headphone_json.to_owned()))
    );

    // 场景 E：Quit 退出刷写同步协调器（ConfigureDownlink(Disabled) 紧接 Quit、未确认超时兜底、无需恢复立退）。
    let mut flush = RestoreFlushTracker::new();
    assert_eq!(flush.on_quit_requested(), QuitFlushDecision::QuitNow);

    flush.on_restore_sync_started(42);
    assert!(flush.has_pending_restore_sync());
    assert_eq!(flush.on_quit_requested(), QuitFlushDecision::WaitForSync);
    assert!(flush.is_waiting_for_quit());
    // 非匹配 seq 不提前退出
    assert!(!flush.on_core_done(41));
    assert!(flush.is_waiting_for_quit());
    // 匹配 seq 到达后立刻触发 quit
    assert!(flush.on_core_done(42));
    assert!(!flush.has_pending_restore_sync());
    assert!(!flush.is_waiting_for_quit());

    // 若服务端无响应，超时兜底清理状态并强制退出
    flush.on_restore_sync_started(99);
    assert_eq!(flush.on_quit_requested(), QuitFlushDecision::WaitForSync);
    assert!(flush.on_quit_timeout());
    assert!(!flush.has_pending_restore_sync());
    assert!(!flush.is_waiting_for_quit());
}

#[test]
fn audio_bridge_same_mode_renegotiation_updates_sender_without_recreating_downlink_stream() {
    let gate = Arc::new(MediaSessionGate::new());
    let _grant = gate.grant();
    let rec = RecordingAudioBackend::default();
    let state = Arc::clone(&rec.state);
    let mut bridge = AudioBridge::new(Box::new(rec), Arc::clone(&gate));
    bridge.update_policy(AudioOutputMode::Hmd, true);

    let (tx1, mut rx1) = tokio::sync::mpsc::channel(4);
    bridge.set_streaming_active(true, Some(tx1));
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.downlink_modes,
            vec![DownlinkCaptureMode::IsolatedVirtualSink]
        );
        st.active_downlink_tx
            .as_ref()
            .unwrap()
            .try_send([0x11u8; PCM_FRAME_BYTES_10MS])
            .unwrap();
    }
    assert_eq!(rx1.try_recv().unwrap(), [0x11u8; PCM_FRAME_BYTES_10MS]);

    // 活跃桌面串流切分辨率或增删虚拟屏再次调用 set_streaming_active(true, new_tx)：
    // 不得触发同模式流重建，原地切换到新 tx 且新 tx 正常收包。
    let (tx2, mut rx2) = tokio::sync::mpsc::channel(4);
    bridge.set_streaming_active(true, Some(tx2));
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.downlink_modes,
            vec![DownlinkCaptureMode::IsolatedVirtualSink],
            "same-mode renegotiation must not recreate PipeWire downlink stream"
        );
        st.active_downlink_tx
            .as_ref()
            .unwrap()
            .try_send([0x22u8; PCM_FRAME_BYTES_10MS])
            .unwrap();
    }
    assert_eq!(rx2.try_recv().unwrap(), [0x22u8; PCM_FRAME_BYTES_10MS]);
    assert!(rx1.try_recv().is_err());
}

#[test]
fn legacy_playback_ring_nonblocking_handles_data_underflow_unauthorized_and_lock_contention() {
    let ring = Arc::new(Mutex::new(VecDeque::<u8>::new()));
    let half_pcm = make_tone_pcm(AUDIO_PCM_10MS_BYTES / 2, 1234);
    ring.lock().unwrap().extend(&half_pcm);

    // 1) 未授权：填零输出静音且不消费环形缓冲数据
    let mut dst = vec![0xAAu8; AUDIO_PCM_10MS_BYTES];
    assert_eq!(fill_pcm_from_ring_nonblocking(&mut dst, false, &ring), 0);
    assert!(dst.iter().all(|&b| b == 0));
    assert_eq!(ring.lock().unwrap().len(), AUDIO_PCM_10MS_BYTES / 2);

    // 2) 互斥锁竞争（模拟主循环持锁写入时 RT_PROCESS 回调尝试 try_lock）：不阻塞且填零输出静音
    {
        let _held_lock = ring.lock().unwrap();
        let mut contended_dst = vec![0x55u8; AUDIO_PCM_10MS_BYTES];
        assert_eq!(
            fill_pcm_from_ring_nonblocking(&mut contended_dst, true, &ring),
            0
        );
        assert!(contended_dst.iter().all(|&b| b == 0));
    }

    // 3) 授权且半帧欠载：前半段拷贝真实 PCM，后半段欠载补零静音
    let mut partial_dst = vec![0xFFu8; AUDIO_PCM_10MS_BYTES];
    let copied = fill_pcm_from_ring_nonblocking(&mut partial_dst, true, &ring);
    assert_eq!(copied, AUDIO_PCM_10MS_BYTES / 2);
    assert_eq!(&partial_dst[..copied], half_pcm.as_slice());
    assert!(partial_dst[copied..].iter().all(|&b| b == 0));
    assert!(ring.lock().unwrap().is_empty());
}

#[test]
fn constant_qp_bitrate_fallback_respects_extreme_driver_qp_bounds_without_panic() {
    // 常规驱动 [0, 51]：码率减半约 +6 QP，码率翻倍约 -6 QP，且限制在 [16, 46]
    assert_eq!(
        compute_constant_qp_for_bitrate(26, 40_000_000, 20_000_000, 0, 51),
        32
    );
    assert_eq!(
        compute_constant_qp_for_bitrate(26, 40_000_000, 80_000_000, 0, 51),
        20
    );
    assert_eq!(
        compute_constant_qp_for_bitrate(26, 40_000_000, 500_000, 0, 51),
        46
    );
    assert_eq!(
        compute_constant_qp_for_bitrate(26, 40_000_000, 400_000_000, 0, 51),
        16
    );

    // 极端驱动 max_qp < 16：绝不 panic，且结果严格位于 [min_qp, max_qp]
    let qp_low_max = compute_constant_qp_for_bitrate(10, 40_000_000, 10_000_000, 0, 12);
    assert!((0..=12).contains(&qp_low_max));
    assert_eq!(qp_low_max, 12);

    let qp_low_max_high_br = compute_constant_qp_for_bitrate(8, 20_000_000, 80_000_000, 4, 10);
    assert!((4..=10).contains(&qp_low_max_high_br));
    assert_eq!(qp_low_max_high_br, 10);

    // 极端驱动 min_qp > 46：绝不 panic，且结果严格位于 [min_qp, max_qp]
    let qp_high_min = compute_constant_qp_for_bitrate(48, 40_000_000, 10_000_000, 48, 51);
    assert!((48..=51).contains(&qp_high_min));
    assert_eq!(qp_high_min, 48);

    // 窄范围驱动 [20, 25] 与异常倒置上下界 (40, 10) 均安全收敛不 panic
    let qp_narrow = compute_constant_qp_for_bitrate(22, 40_000_000, 5_000_000, 20, 25);
    assert!((20..=25).contains(&qp_narrow));
    let qp_inverted = compute_constant_qp_for_bitrate(26, 40_000_000, 20_000_000, 40, 10);
    assert!((10..=40).contains(&qp_inverted));
}

#[tokio::test]
async fn e2e_desktop_abr_preserves_target_across_renegotiation_resize_and_partial_virtual_display_close()
 {
    let tmp = tempfile::tempdir().unwrap();
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("run"));
    let cfg_path = tmp.path().join("config.json");

    let audio_backend = RecordingAudioBackend::default();
    let audio_state = Arc::clone(&audio_backend.state);

    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.config_file_path = Some(cfg_path);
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
    cfg.async_capability_probe = false;
    cfg.host_capabilities_override = Some(HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            vulkan_external_memory_dma_buf: true,
            vulkan_external_memory_opaque_fd: true,
            vulkan_external_semaphore_fd: true,
        },
        desktop_portal: DesktopPortalCapabilities {
            pipewire_audio: true,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    });
    cfg.desktop_frame_provider_factory = Some(Arc::new(|_gpu, _w, _h| {
        Ok(Box::new(TestPatternFrameProvider::new()))
    }));
    cfg.virtual_display_provider = Some(Arc::new(InMemoryVirtualOutputProvider::new()));
    cfg.gui_launch_spec = GuiLaunchSpec::default();
    cfg.ch0_keepalive_interval = Duration::from_secs(60);
    cfg.swapchain_alloc_mode = SwapchainAllocMode::default();
    cfg.frame_consume_mode = FrameConsumeMode::Immediate;
    cfg.clipboard_backend = Some(Box::new(NullClipboard));
    cfg.audio_backend = Some(Box::new(audio_backend));
    cfg.tray_backend = Some(Box::new(NullTray));
    cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo {
        display_id: "disp_1".to_owned(),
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
    cfg.shm_name = "pico-desktop-abr-r1-e2e".to_owned();

    let runtime = start_agent_runtime(cfg).await.unwrap();
    let (mut tcp, mut rx_buf) = handshake_and_authorize_mock_headset(runtime.main_tcp_addr).await;

    // 开启自动码率 + 仅头戴发声，同时检验桌面重协商期间不重建 Hmd 虚拟 Sink
    let settings = StreamingSettings {
        game_auto_bitrate: true,
        audio_output: AudioOutputMode::Hmd,
        ..StreamingSettings::default()
    };
    send_gui_command(
        &runtime_paths.gui_socket(),
        ControlCommand::UpdateStreamingSettings(settings),
    )
    .await;

    // 1) 创建 1 块虚拟屏并与主物理屏组成双屏桌面串流（总上限 = 40_000 + 40_000 = 80_000 kbps）
    let add_vdisp = Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayRequest(
        AddVirtualDisplayRequest {
            request_id: "reqAddV01".to_owned(),
            frame_rate: 60,
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &add_vdisp).unwrap())
        .await
        .unwrap();
    let vdisp_id = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(resp))) =
                decode_ch1_event(&frame.payload)
        {
            break resp.display_info.unwrap().display_id;
        }
    };

    let start_req = Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingRequest(
        StartDisplayStreamingRequest {
            request_id: "reqDeskAbr01".to_owned(),
            streaming_params: vec![
                DisplayStreamingParam {
                    display_id: "disp_1".to_owned(),
                    resolution: Some(DisplayResolution {
                        width: 1920.0,
                        height: 1080.0,
                        scale: 1.0,
                    }),
                    frame_rate: 60,
                    bitrate_kbps: 40_000,
                    ..Default::default()
                },
                DisplayStreamingParam {
                    display_id: vdisp_id.clone(),
                    resolution: Some(DisplayResolution {
                        width: 1920.0,
                        height: 1080.0,
                        scale: 1.0,
                    }),
                    frame_rate: 60,
                    bitrate_kbps: 40_000,
                    ..Default::default()
                },
            ],
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &start_req).unwrap())
        .await
        .unwrap();

    let sess_req = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req))) =
                decode_ch1_event(&frame.payload)
            && req.action_type == SessionActionType::Desktop.as_i32()
        {
            break *req;
        }
    };
    let sp = sess_req.session_param.unwrap();
    let make_desktop_resp = |req_id: String, sp_in: &SessionParam| {
        let video_tracks = sp_in
            .video_tracks
            .iter()
            .enumerate()
            .map(|(i, vt)| VideoTrack {
                track_id: vt.track_id.clone(),
                display_or_eye_name: vt.display_or_eye_name.clone(),
                codec_param: None,
                transport: Some(TransportParam {
                    connection_type: ConnectionType::Tcp.as_i32(),
                    direction: TrackDirection::Recv.as_i32(),
                    channel_id: if i == 0 { 5 } else { 7 + (i as u32 - 1) },
                }),
                framing: None,
                src_width: vt.src_width,
                src_height: vt.src_height,
                display_width: vt.display_width,
                display_height: vt.display_height,
            })
            .collect();
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: req_id,
                action_type: SessionActionType::Desktop.as_i32(),
                session_param: Some(SessionParam {
                    session_id: sp_in.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: vec![AudioTrack {
                        track_id: sp_in.audio_tracks[0].track_id.clone(),
                        codec_param: Some(AudioCodecParam::default_pcm_48k_stereo()),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 3,
                        }),
                        framing: Some(StreamFramingParam {
                            mode: DEFAULT_STREAM_FRAMING_MODE,
                        }),
                    }],
                    video_tracks,
                    control_track: Some(ControlTrack {
                        track_id: sp_in.control_track.as_ref().unwrap().track_id.clone(),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Duplex.as_i32(),
                            channel_id: 6,
                        }),
                    }),
                    udp_probe: None,
                }),
            },
        )))
    };

    let init_resp = make_desktop_resp(sess_req.request_id.clone(), &sp);
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &init_resp).unwrap())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let initial_view = runtime.state_rx.borrow().clone();
    assert_eq!(initial_view.streaming_telemetry.active_video_tracks, 2);
    assert_eq!(
        initial_view.streaming_telemetry.abr_ceiling_bitrate_kbps,
        80_000
    );
    let downlink_configures_before_reneg = {
        let st = audio_state.lock().unwrap();
        assert_eq!(
            st.downlink_modes.last().copied(),
            Some(DownlinkCaptureMode::IsolatedVirtualSink)
        );
        assert_eq!(
            st.downlink_modes
                .iter()
                .filter(|m| **m == DownlinkCaptureMode::IsolatedVirtualSink)
                .count(),
            1
        );
        st.downlink_modes.len()
    };

    // 2) L3：桌面模式固定关闭 ABR，即使注入 8% 丢包也保持原上限 80_000 kbps（每屏 40_000 kbps）
    let (abr_tx, abr_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::EvaluateAbrSample {
            sample: AbrSignalSample {
                now_ms: 10_000,
                rtt_us: Some(6_000),
                window_loss_ratio: 0.08,
                queue_depth: 0,
                queue_capacity: 512,
                queue_dropped_delta: 0,
                queue_wait_ms: 0,
            },
            reply: abr_tx,
        })
        .await
        .unwrap();
    let dec = abr_rx.await.unwrap();
    assert!(!dec.active, "Desktop mode must keep ABR disabled");
    assert_eq!(dec.target_bitrate_kbps, 80_000);

    // 查询实际运行的桌面编码器工作线程（有可用 Vulkan Video 时校验真实编码器码率同步）
    async fn query_worker_bitrates(
        control_tx: &tokio::sync::mpsc::Sender<RuntimeControlCommand>,
    ) -> std::collections::BTreeMap<String, u32> {
        let (tx, rx) = oneshot::channel();
        control_tx
            .send(RuntimeControlCommand::QueryDesktopWorkerBitrates(tx))
            .await
            .unwrap();
        rx.await.unwrap()
    }
    async fn wait_worker_bitrate(
        control_tx: &tokio::sync::mpsc::Sender<RuntimeControlCommand>,
        display_id: &str,
        expected: u32,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let map = query_worker_bitrates(control_tx).await;
            if map.get(display_id).copied() == Some(expected) {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "expected desktop worker {display_id} applied bitrate {expected}, got {:?}",
                    map
                );
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    let workers_after_abr = query_worker_bitrates(&runtime.control_tx).await;
    assert!(
        workers_after_abr.is_empty() || workers_after_abr.len() == 2,
        "expected either 0 (headless) or 2 active desktop workers, got {:?}",
        workers_after_abr
    );
    let has_gpu_workers = !workers_after_abr.is_empty();
    if has_gpu_workers {
        wait_worker_bitrate(&runtime.control_tx, "disp_1", 40_000).await;
        wait_worker_bitrate(&runtime.control_tx, &vdisp_id, 40_000).await;
    }

    // 3) 路径 A（start_or_update_desktop_workers）：再次收到 SetStreamingSessionParamResponse(Desktop)
    //    必须保持桌面原生上限（每屏 40_000 kbps，ABR 仍禁用），且不销毁重建 Hmd 下行音频流。
    let reneg_resp = make_desktop_resp("reqReneg01".to_owned(), &sp);
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &reneg_resp).unwrap())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    {
        let st = audio_state.lock().unwrap();
        assert_eq!(
            st.downlink_modes.len(),
            downlink_configures_before_reneg,
            "Desktop renegotiation must not recreate PipeWire Hmd virtual sink"
        );
        assert!(st.active_downlink_tx.is_some());
    }
    let after_reneg_view = runtime.state_rx.borrow().clone();
    assert!(!after_reneg_view.streaming_telemetry.abr_active);
    assert_eq!(
        after_reneg_view.streaming_telemetry.target_bitrate_kbps,
        80_000
    );
    if has_gpu_workers {
        wait_worker_bitrate(&runtime.control_tx, "disp_1", 40_000).await;
        wait_worker_bitrate(&runtime.control_tx, &vdisp_id, 40_000).await;
    }

    // 4) 路径 B（handle_change_display_streaming_param_request）：修改主屏分辨率/码率至 60_000 kbps
    //    桌面模式禁用 ABR，总目标同步升至 100_000 kbps（主屏 60_000 kbps、虚拟屏 40_000 kbps）。
    let change_req = Ch1EventEnvelope::Auth(AuthCh1Event::ChangeDisplayStreamingParamRequest(
        ChangeDisplayStreamingParamRequest {
            request_id: "reqChgParam01".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "disp_1".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 2560.0,
                    height: 1440.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 60_000,
                ..Default::default()
            }],
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &change_req).unwrap())
        .await
        .unwrap();
    let chg_sess_req = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req))) =
                decode_ch1_event(&frame.payload)
            && req.action_type == SessionActionType::Desktop.as_i32()
        {
            break *req;
        }
    };
    tokio::time::sleep(Duration::from_millis(60)).await;

    let after_change_view = runtime.state_rx.borrow().clone();
    assert!(!after_change_view.streaming_telemetry.abr_active);
    assert_eq!(
        after_change_view
            .streaming_telemetry
            .abr_ceiling_bitrate_kbps,
        100_000
    );
    assert_eq!(
        after_change_view.streaming_telemetry.target_bitrate_kbps,
        100_000
    );
    if has_gpu_workers {
        wait_worker_bitrate(&runtime.control_tx, "disp_1", 60_000).await;
        wait_worker_bitrate(&runtime.control_tx, &vdisp_id, 40_000).await;
    }
    // 回发对应 SetStreamingSessionParamResponse，进一步验证重协商后仍保持 60_000 / 40_000
    let chg_sp = chg_sess_req.session_param.unwrap();
    let chg_resp = make_desktop_resp(chg_sess_req.request_id, &chg_sp);
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &chg_resp).unwrap())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    if has_gpu_workers {
        wait_worker_bitrate(&runtime.control_tx, "disp_1", 60_000).await;
        wait_worker_bitrate(&runtime.control_tx, &vdisp_id, 40_000).await;
    }

    // 5) 路径 C（handle_closed_displays_stream_cleanup）：关闭虚拟屏，仅保留 disp_1（60_000 kbps）
    //    总上限与目标码率同步收敛为 60_000 kbps，ABR 保持禁用。
    let close_req =
        Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(CloseDisplayRequest {
            request_id: "reqCloseV01".to_owned(),
            display_id: vec![vdisp_id.clone()],
        }));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &close_req).unwrap())
        .await
        .unwrap();
    let _close_reneg = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req))) =
                decode_ch1_event(&frame.payload)
            && req.action_type == SessionActionType::Desktop.as_i32()
        {
            break *req;
        }
    };
    tokio::time::sleep(Duration::from_millis(60)).await;

    let after_close_view = runtime.state_rx.borrow().clone();
    assert_eq!(after_close_view.streaming_telemetry.active_video_tracks, 1);
    assert_eq!(
        after_close_view
            .streaming_telemetry
            .abr_ceiling_bitrate_kbps,
        60_000
    );
    assert_eq!(
        after_close_view.streaming_telemetry.target_bitrate_kbps,
        60_000
    );
    assert!(!after_close_view.streaming_telemetry.abr_active);
    if has_gpu_workers {
        wait_worker_bitrate(&runtime.control_tx, "disp_1", 60_000).await;
        let final_workers = query_worker_bitrates(&runtime.control_tx).await;
        assert!(!final_workers.contains_key(&vdisp_id));
    }

    runtime.shutdown().await;
}
