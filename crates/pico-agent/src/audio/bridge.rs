use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use pico_protocol::config::{
    AudioOutputMode, DEFAULT_AUDIO_MIC_VOLUME_PCT, clamp_audio_mic_volume_pct,
};
use pico_protocol::frame::encode_mux_frame_bytes;

use crate::connection_slot::ConnId;
use crate::media_gate::MediaSessionGate;
use crate::protocol_session::MediaOutboundItem;

use super::pipeline::{
    AUDIO_PCM_10MS_BYTES, AudioError, DownlinkAudioPipeline, DownlinkCaptureMode, PcmAudioFormat,
    PcmFrame10ms,
};
use super::routing::{AudioIoBackend, push_bounded_pcm};

// =============================================================================
// AudioBridge：双向 48kHz PCM 音频策略门禁与虚拟设备桥接
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioGateDecision {
    Allowed,
    BlockedUnauthorized,
    BlockedByPolicy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioBridgeStats {
    pub downlink_blocked_unauthorized: u64,
    pub headset_mic_allowed_frames: u64,
    pub headset_mic_blocked_unauthorized: u64,
    pub headset_mic_blocked_policy: u64,
    pub headset_mic_invalid_frames: u64,
    pub headset_mic_buffered_bytes: usize,
    pub downlink_sent_frames: u64,
    pub downlink_suppressed_silence_frames: u64,
}

const fn encode_audio_output_mode(mode: AudioOutputMode) -> u8 {
    match mode {
        AudioOutputMode::Hmd => 0,
        AudioOutputMode::Both => 1,
        AudioOutputMode::Pc => 2,
    }
}

const fn decode_audio_output_mode(code: u8) -> AudioOutputMode {
    match code {
        0 => AudioOutputMode::Hmd,
        1 => AudioOutputMode::Both,
        _ => AudioOutputMode::Pc,
    }
}

#[derive(Default)]
struct DownlinkDirectAtomicStats {
    sent_frames: AtomicU64,
    suppressed_silence_frames: AtomicU64,
    blocked_unauthorized: AtomicU64,
}

enum DownlinkDirectInject {
    RawPcm {
        pcm: Vec<u8>,
        reply: tokio::sync::oneshot::Sender<usize>,
    },
}

struct DownlinkDirectHandle {
    conn_id: ConnId,
    session_gen: u64,
    media_epoch: u64,
    hmd_audio_ch: u8,
    pcm_tx: tokio::sync::mpsc::Sender<PcmFrame10ms>,
    inject_tx: tokio::sync::mpsc::Sender<DownlinkDirectInject>,
    output_mode_code: Arc<AtomicU8>,
    task_abort: tokio::task::AbortHandle,
}

/// 48kHz 双向 PCM 音频桥接核：下行（PC → 头显）与上行（头显麦克风 → PipeWire 虚拟麦克风）
/// 均强制受 `MediaSessionGate` 原子世代检查。
///
/// 未授权、待确认、旧世代或已断开状态下，绝不暴露未授权虚拟设备、也绝不向网络外发 PCM。
pub struct AudioBridge {
    format: PcmAudioFormat,
    media_gate: Arc<MediaSessionGate>,
    backend: Box<dyn AudioIoBackend>,
    mic_enabled: bool,
    mic_volume_pct: u8,
    downlink_pcm_tx: Option<tokio::sync::mpsc::Sender<PcmFrame10ms>>,
    direct_downlink: Option<DownlinkDirectHandle>,
    direct_stats: Arc<DownlinkDirectAtomicStats>,
    downlink_pipeline: DownlinkAudioPipeline,
    headset_mic_ring: VecDeque<u8>,
    stats: AudioBridgeStats,
}

impl fmt::Debug for AudioBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioBridge")
            .field("format", &self.format)
            .field("output_mode", &self.output_mode())
            .field("mic_enabled", &self.mic_enabled)
            .field("mic_volume_pct", &self.mic_volume_pct)
            .field("streaming_active", &self.is_streaming_active())
            .field("headset_mic_buffered_bytes", &self.headset_mic_ring.len())
            .field("stats", &self.stats())
            .finish()
    }
}

impl AudioBridge {
    /// 头显麦克风上行入站有界环形缓冲上限（200 ms = 20 × 10 ms = 38,400 B）。
    const HEADSET_MIC_RING_MAX_BYTES: usize = AUDIO_PCM_10MS_BYTES * 20;

    pub fn new(backend: Box<dyn AudioIoBackend>, media_gate: Arc<MediaSessionGate>) -> Self {
        Self {
            format: PcmAudioFormat::default(),
            media_gate,
            backend,
            mic_enabled: true,
            mic_volume_pct: DEFAULT_AUDIO_MIC_VOLUME_PCT,
            downlink_pcm_tx: None,
            direct_downlink: None,
            direct_stats: Arc::new(DownlinkDirectAtomicStats::default()),
            downlink_pipeline: DownlinkAudioPipeline::new(),
            headset_mic_ring: VecDeque::with_capacity(AUDIO_PCM_10MS_BYTES * 4),
            stats: AudioBridgeStats::default(),
        }
    }

    pub const fn format(&self) -> PcmAudioFormat {
        self.format
    }

    pub fn stats(&self) -> AudioBridgeStats {
        let mut s = self.stats;
        s.downlink_sent_frames = s
            .downlink_sent_frames
            .saturating_add(self.direct_stats.sent_frames.load(Ordering::Acquire));
        s.downlink_suppressed_silence_frames = s.downlink_suppressed_silence_frames.saturating_add(
            self.direct_stats
                .suppressed_silence_frames
                .load(Ordering::Acquire),
        );
        s.downlink_blocked_unauthorized = s.downlink_blocked_unauthorized.saturating_add(
            self.direct_stats
                .blocked_unauthorized
                .load(Ordering::Acquire),
        );
        s
    }

    pub const fn output_mode(&self) -> AudioOutputMode {
        self.downlink_pipeline.output_mode()
    }

    pub const fn mic_enabled(&self) -> bool {
        self.mic_enabled
    }

    pub const fn mic_volume_pct(&self) -> u8 {
        self.mic_volume_pct
    }

    pub const fn is_streaming_active(&self) -> bool {
        self.downlink_pipeline.is_streaming_active()
    }

    pub const fn downlink_capture_mode(&self) -> DownlinkCaptureMode {
        self.downlink_pipeline.capture_mode()
    }

    pub fn update_policy(&mut self, output_mode: AudioOutputMode, mic_enabled: bool) {
        self.update_policy_with_volume(output_mode, mic_enabled, self.mic_volume_pct);
    }

    pub fn update_policy_with_volume(
        &mut self,
        output_mode: AudioOutputMode,
        mic_enabled: bool,
        mic_volume_pct: u8,
    ) {
        let prev_output = self.output_mode();
        let prev_mic = self.mic_enabled;
        self.mic_enabled = mic_enabled;
        self.mic_volume_pct = clamp_audio_mic_volume_pct(mic_volume_pct);
        self.downlink_pipeline.set_output_mode(output_mode);
        if let Some(ref direct) = self.direct_downlink {
            direct
                .output_mode_code
                .store(encode_audio_output_mode(output_mode), Ordering::Release);
        }

        if !mic_enabled || self.mic_volume_pct == 0 {
            if !mic_enabled {
                self.headset_mic_ring.clear();
                self.stats.headset_mic_buffered_bytes = 0;
            }
            self.backend.flush_virtual_mic();
        }

        if self.is_streaming_active() {
            if prev_output != output_mode {
                let desired_mode = self.downlink_pipeline.capture_mode();
                let tx = if desired_mode == DownlinkCaptureMode::Disabled {
                    None
                } else {
                    self.downlink_pcm_tx.clone()
                };
                if let Err(err) = self.backend.configure_downlink_capture(desired_mode, tx) {
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        ?err,
                        ?desired_mode,
                        "failed to reconfigure PipeWire downlink capture on output mode change"
                    );
                }
            }
            if prev_mic != mic_enabled || mic_enabled {
                let muted = !mic_enabled || self.mic_volume_pct == 0;
                if let Err(err) = self.backend.configure_virtual_mic(true, muted) {
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        ?err,
                        mic_enabled,
                        "failed to update PipeWire virtual mic state on policy change"
                    );
                }
            }
        } else if !mic_enabled {
            self.backend.stop_streams();
        }
    }

    fn stop_direct_downlink_task(&mut self) {
        if let Some(direct) = self.direct_downlink.take() {
            direct.task_abort.abort();
        }
    }

    /// 绑定（或停用）直连 TCP 媒体出站队列的下行音频转发任务：
    /// PipeWire 采集到的 10 ms PCM 帧直接经独立转发任务完成静音门控与 `MuxFrame` 封装并写入 `media_tx`，
    /// **不再每包唤醒 `DaemonCore` 主事件循环**。
    pub fn set_direct_media_streaming(
        &mut self,
        target: Option<(
            ConnId,
            u64,
            u64,
            u8,
            tokio::sync::mpsc::Sender<MediaOutboundItem>,
        )>,
    ) {
        let Some((conn_id, session_gen, media_epoch, hmd_audio_ch, media_tx)) = target else {
            self.set_streaming_active(false, None);
            return;
        };
        if !self.media_gate.is_frame_authorized(session_gen) {
            self.set_streaming_active(false, None);
            return;
        }
        if let Some(ref existing) = self.direct_downlink
            && existing.conn_id == conn_id
            && existing.session_gen == session_gen
            && existing.media_epoch == media_epoch
            && existing.hmd_audio_ch == hmd_audio_ch
            && !existing.pcm_tx.is_closed()
        {
            existing.output_mode_code.store(
                encode_audio_output_mode(self.output_mode()),
                Ordering::Release,
            );
            let pcm_tx = existing.pcm_tx.clone();
            self.set_streaming_active_internal(true, Some(pcm_tx));
            return;
        }

        self.stop_direct_downlink_task();
        let (pcm_tx, mut pcm_rx) = tokio::sync::mpsc::channel::<PcmFrame10ms>(64);
        let (inject_tx, mut inject_rx) = tokio::sync::mpsc::channel::<DownlinkDirectInject>(16);
        let output_mode_code =
            Arc::new(AtomicU8::new(encode_audio_output_mode(self.output_mode())));
        let mode_bg = Arc::clone(&output_mode_code);
        let gate_bg = Arc::clone(&self.media_gate);
        let stats_bg = Arc::clone(&self.direct_stats);

        let task_abort = tokio::spawn(async move {
            let mut pipeline = DownlinkAudioPipeline::new();
            pipeline.set_streaming_active(true);
            let mut prev_sent = 0u64;
            let mut prev_suppressed = 0u64;

            let process_chunk = |pcm: &[u8],
                                 pipeline: &mut DownlinkAudioPipeline,
                                 prev_sent: &mut u64,
                                 prev_suppressed: &mut u64|
             -> Option<usize> {
                if !gate_bg.is_frame_authorized(session_gen) {
                    pipeline.reset();
                    stats_bg
                        .blocked_unauthorized
                        .fetch_add(1, Ordering::AcqRel);
                    return None;
                }
                let cur_mode = decode_audio_output_mode(mode_bg.load(Ordering::Acquire));
                pipeline.set_output_mode(cur_mode);
                let frames = pipeline.process_captured_pcm(pcm);
                let pipe_stats = pipeline.stats();
                let sent_delta = pipe_stats.sent_frames.saturating_sub(*prev_sent);
                let supp_delta = pipe_stats
                    .suppressed_silence_frames
                    .saturating_sub(*prev_suppressed);
                *prev_sent = pipe_stats.sent_frames;
                *prev_suppressed = pipe_stats.suppressed_silence_frames;
                if sent_delta > 0 {
                    stats_bg.sent_frames.fetch_add(sent_delta, Ordering::AcqRel);
                }
                if supp_delta > 0 {
                    stats_bg
                        .suppressed_silence_frames
                        .fetch_add(supp_delta, Ordering::AcqRel);
                }

                let mut delivered = 0usize;
                for frame in frames {
                    if let Ok(mux_bytes) = encode_mux_frame_bytes(hmd_audio_ch, &frame) {
                        match media_tx.try_send(MediaOutboundItem::Single {
                            media_epoch,
                            frame: mux_bytes,
                        }) {
                            Ok(()) => delivered += 1,
                            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                return None;
                            }
                        }
                    }
                }
                Some(delivered)
            };

            loop {
                tokio::select! {
                    biased;
                    inj = inject_rx.recv() => {
                        match inj {
                            Some(DownlinkDirectInject::RawPcm { pcm, reply }) => {
                                match process_chunk(&pcm, &mut pipeline, &mut prev_sent, &mut prev_suppressed) {
                                    Some(sent) => {
                                        let _ = reply.send(sent);
                                    }
                                    None => {
                                        let _ = reply.send(0);
                                        break;
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                    pcm_opt = pcm_rx.recv() => {
                        match pcm_opt {
                            Some(frame) => {
                                if process_chunk(&frame, &mut pipeline, &mut prev_sent, &mut prev_suppressed).is_none() {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                }
            }
        })
        .abort_handle();

        self.direct_downlink = Some(DownlinkDirectHandle {
            conn_id,
            session_gen,
            media_epoch,
            hmd_audio_ch,
            pcm_tx: pcm_tx.clone(),
            inject_tx,
            output_mode_code,
            task_abort,
        });
        self.set_streaming_active_internal(true, Some(pcm_tx));
    }

    /// 供集成测试注入合成下行 PCM 并经直发转发任务回传实际投递帧数；未处于活跃直发流时立即回复 `0`。
    pub fn inject_test_downlink_pcm(
        &self,
        pcm: Vec<u8>,
        reply: tokio::sync::oneshot::Sender<usize>,
    ) {
        if let Some(ref direct) = self.direct_downlink
            && let Ok(permit) = direct.inject_tx.try_reserve()
        {
            permit.send(DownlinkDirectInject::RawPcm { pcm, reply });
            return;
        }
        let _ = reply.send(0);
    }

    /// 启停活跃无线串流的双向 PipeWire 音频通路（仅在已授权的桌面或 VR 串流期间激活）。
    pub fn set_streaming_active(
        &mut self,
        active: bool,
        downlink_pcm_tx: Option<tokio::sync::mpsc::Sender<PcmFrame10ms>>,
    ) {
        self.stop_direct_downlink_task();
        self.set_streaming_active_internal(active, downlink_pcm_tx);
    }

    fn set_streaming_active_internal(
        &mut self,
        active: bool,
        downlink_pcm_tx: Option<tokio::sync::mpsc::Sender<PcmFrame10ms>>,
    ) {
        let authorized = self.media_gate.current_authorized_gen() != 0;
        let effective_active = active && authorized;
        self.downlink_pipeline
            .set_streaming_active(effective_active);

        if !effective_active {
            self.downlink_pcm_tx = None;
            self.stop_direct_downlink_task();
            self.headset_mic_ring.clear();
            self.stats.headset_mic_buffered_bytes = 0;
            self.backend.flush_virtual_mic();
            let _ = self.backend.configure_virtual_mic(false, true);
            let _ = self
                .backend
                .configure_downlink_capture(DownlinkCaptureMode::Disabled, None);
            return;
        }

        self.downlink_pcm_tx = downlink_pcm_tx;
        let desired_mode = self.downlink_pipeline.capture_mode();
        let tx = if desired_mode == DownlinkCaptureMode::Disabled {
            None
        } else {
            self.downlink_pcm_tx.clone()
        };
        if let Err(err) = self.backend.configure_downlink_capture(desired_mode, tx) {
            tracing::warn!(
                target: super::LOG_TARGET,
                ?err,
                ?desired_mode,
                "failed to configure PipeWire downlink capture for active streaming session"
            );
        }
        let mic_muted = !self.mic_enabled || self.mic_volume_pct == 0;
        if let Err(err) = self.backend.configure_virtual_mic(true, mic_muted) {
            tracing::warn!(
                target: super::LOG_TARGET,
                ?err,
                "failed to start PipeWire virtual microphone source for active streaming session"
            );
        }
    }

    /// 处理从本机 PipeWire 下行采集到的任意长度 PC PCM，输出经 `1,920 B` 切帧与静音门控后的待发送音频帧。
    pub fn process_pc_downlink_capture(
        &mut self,
        frame_gen: u64,
        pcm_s16le: &[u8],
    ) -> Vec<Vec<u8>> {
        if !self.media_gate.is_frame_authorized(frame_gen) {
            self.downlink_pipeline.reset();
            self.stats.downlink_blocked_unauthorized =
                self.stats.downlink_blocked_unauthorized.saturating_add(1);
            return Vec::new();
        }
        let frames = self.downlink_pipeline.process_captured_pcm(pcm_s16le);
        let pipe_stats = self.downlink_pipeline.stats();
        self.stats.downlink_sent_frames = pipe_stats.sent_frames;
        self.stats.downlink_suppressed_silence_frames = pipe_stats.suppressed_silence_frames;
        frames
    }

    pub fn stop_all(&mut self) {
        self.downlink_pcm_tx = None;
        self.stop_direct_downlink_task();
        self.downlink_pipeline.reset();
        self.headset_mic_ring.clear();
        self.stats.headset_mic_buffered_bytes = 0;
        self.backend.flush_virtual_mic();
        let _ = self.backend.configure_virtual_mic(false, true);
        let _ = self
            .backend
            .configure_downlink_capture(DownlinkCaptureMode::Disabled, None);
        self.backend.stop_streams();
    }

    /// 消费阶段 2 头显麦克风上行入站 PCM（`HMD -> PC AudioTrack[1], dir=Recv`）：
    /// - 严格校验 `MediaSessionGate::is_frame_authorized(frame_gen)`、`audio_mic_enabled` 以及 S16LE 帧字节对齐；
    /// - 麦克风采集音量由头显端按 `audio.micVolume` 调节，PC 侧原样透传 PCM 样本（绝不做二次软件放大或硬削波；
    ///   仅当 `mic_volume_pct == 0` 显式静音时写入等长静音帧兜底）。
    pub fn ingest_headset_mic_pcm(
        &mut self,
        frame_gen: u64,
        pcm_s16le: &[u8],
    ) -> Result<AudioGateDecision, AudioError> {
        if !self.media_gate.is_frame_authorized(frame_gen) {
            self.headset_mic_ring.clear();
            self.stats.headset_mic_buffered_bytes = 0;
            self.backend.flush_virtual_mic();
            self.backend.stop_streams();
            self.stats.headset_mic_blocked_unauthorized = self
                .stats
                .headset_mic_blocked_unauthorized
                .saturating_add(1);
            return Ok(AudioGateDecision::BlockedUnauthorized);
        }
        if !self.mic_enabled {
            self.headset_mic_ring.clear();
            self.stats.headset_mic_buffered_bytes = 0;
            self.backend.flush_virtual_mic();
            self.stats.headset_mic_blocked_policy =
                self.stats.headset_mic_blocked_policy.saturating_add(1);
            return Ok(AudioGateDecision::BlockedByPolicy);
        }
        if !self.format.is_aligned_pcm(pcm_s16le.len()) {
            self.stats.headset_mic_invalid_frames =
                self.stats.headset_mic_invalid_frames.saturating_add(1);
            return Err(AudioError::InvalidPcmFrameLength {
                len: pcm_s16le.len(),
                stride: self.format.frame_stride_bytes(),
            });
        }

        if self.mic_volume_pct == 0 {
            let muted = vec![0u8; pcm_s16le.len()];
            push_bounded_pcm(
                &mut self.headset_mic_ring,
                &muted,
                Self::HEADSET_MIC_RING_MAX_BYTES,
            );
            let _ = self.backend.push_virtual_mic_pcm(&muted);
        } else {
            push_bounded_pcm(
                &mut self.headset_mic_ring,
                pcm_s16le,
                Self::HEADSET_MIC_RING_MAX_BYTES,
            );
            let _ = self.backend.push_virtual_mic_pcm(pcm_s16le);
        }
        self.stats.headset_mic_buffered_bytes = self.headset_mic_ring.len();
        self.stats.headset_mic_allowed_frames =
            self.stats.headset_mic_allowed_frames.saturating_add(1);
        Ok(AudioGateDecision::Allowed)
    }

    /// 取出已缓冲的头显麦克风上行 PCM（按 S16LE 帧步长对齐，供测试或上层消费者读取）。
    pub fn drain_headset_mic_pcm(&mut self, max_bytes: usize) -> Vec<u8> {
        let stride = self.format.frame_stride_bytes();
        let avail = self.headset_mic_ring.len().min(max_bytes);
        let aligned = avail - (avail % stride);
        let out: Vec<u8> = self.headset_mic_ring.drain(..aligned).collect();
        self.stats.headset_mic_buffered_bytes = self.headset_mic_ring.len();
        out
    }
}
