use std::time::Duration;

use pico_protocol::config::AudioOutputMode;

/// 阶段 1/2 实证双向 PCM 音频基线参数：48000Hz / 2ch / 16-bit signed LE。
pub const AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
pub const AUDIO_BITS_PER_SAMPLE: u16 = 16;
pub const AUDIO_BYTES_PER_SAMPLE: usize = (AUDIO_BITS_PER_SAMPLE / 8) as usize;
pub const AUDIO_FRAME_STRIDE_BYTES: usize = (AUDIO_CHANNELS as usize) * AUDIO_BYTES_PER_SAMPLE;
/// 每 10ms 音频帧采样帧数（480 frames @ 48kHz）。
pub const AUDIO_PCM_10MS_FRAMES: usize = (AUDIO_SAMPLE_RATE_HZ as usize) / 100;
/// 10ms PCM 帧字节数：480 帧 × 2 声道 × 2 字节 = 1,920 字节（`Ch 0x03` 固定无内层头载荷）。
pub const AUDIO_PCM_10MS_BYTES: usize = AUDIO_PCM_10MS_FRAMES * AUDIO_FRAME_STRIDE_BYTES;
/// 下行固定 10ms 48kHz 双声道 `s16le` 定长帧字节数（1,920 字节）。
pub const PCM_FRAME_BYTES_10MS: usize = AUDIO_PCM_10MS_BYTES;
/// 下行 PipeWire `RT_PROCESS` 零堆分配定长 10ms PCM 帧。
pub type PcmFrame10ms = [u8; PCM_FRAME_BYTES_10MS];

/// 下行静音门控默认峰值阈值（`i16` 绝对值，约 `-72 dBFS`，过滤数字零与极低底噪而不误切轻声语音）。
pub const DEFAULT_SILENCE_PEAK_THRESHOLD_I16: i16 = 8;
/// 下行静音门控默认尾音保持帧数（`20 × 10 ms = 200 ms`，防止字尾截断或爆音）。
pub const DEFAULT_SILENCE_HANGOVER_FRAMES: u32 = 20;

/// PipeWire 虚拟麦克风源节点名与展示名称（标准属性，不硬编码硬件声卡名）。
pub const PIPEWIRE_VIRTUAL_MIC_NODE_NAME: &str = "pico-headset-microphone";
pub const PIPEWIRE_VIRTUAL_MIC_NODE_DESC: &str = "PICO Headset Microphone";

/// PipeWire 仅头戴模式临时虚拟输出 Sink 节点名与展示名称（标准属性，用毕自动销毁）。
pub const PIPEWIRE_VIRTUAL_SINK_NODE_NAME: &str = "pico-headset-audio";
pub const PIPEWIRE_VIRTUAL_SINK_NODE_DESC: &str = "PICO Headset Audio";

/// PipeWire 虚拟麦克风环形缓冲容量上限（120 ms = 12 × 1,920 B，控制端到端抖动延迟）。
pub(super) const VIRTUAL_MIC_RING_MAX_BYTES: usize = AUDIO_PCM_10MS_BYTES * 12;
/// 新建 HMD 虚拟 Sink 后等待 WirePlumber 完成节点扫描的延迟时长。
pub(super) const HMD_ROUTE_APPLY_DELAY: Duration = Duration::from_millis(80);
/// 退出 PipeWire 工作线程前等待 `default.audio.sink` 恢复写操作经 `core.sync(0)` 服务端确认的兜底超时。
pub(super) const HMD_RESTORE_SYNC_QUIT_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmAudioFormat {
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
}

impl Default for PcmAudioFormat {
    fn default() -> Self {
        Self {
            sample_rate_hz: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS,
            bits_per_sample: AUDIO_BITS_PER_SAMPLE,
        }
    }
}

impl PcmAudioFormat {
    pub const fn frame_stride_bytes(self) -> usize {
        (self.channels as usize) * ((self.bits_per_sample / 8) as usize)
    }

    pub const fn is_aligned_pcm(&self, byte_len: usize) -> bool {
        let stride = self.frame_stride_bytes();
        stride > 0 && byte_len > 0 && byte_len.is_multiple_of(stride)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error(
        "invalid 48kHz stereo 16-bit PCM frame length: {len} bytes (must be a positive multiple of {stride})"
    )]
    InvalidPcmFrameLength { len: usize, stride: usize },

    #[error("PipeWire audio backend unavailable or I/O failed: {0}")]
    Backend(String),
}

/// PC → 头显下行音频的 PipeWire 采集策略。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DownlinkCaptureMode {
    /// 停用下行采集（空闲/未授权/`AudioOutputMode::Pc`）。
    #[default]
    Disabled,
    /// `AudioOutputMode::Both`：监听当前默认输出 Sink 的 Monitor 端口，电脑扬声器正常发声。
    MonitorDefaultSink,
    /// `AudioOutputMode::Hmd`：创建临时虚拟 `Audio/Sink` 接管会话音频，电脑外放静音且绝不静音物理 Monitor。
    IsolatedVirtualSink,
}

impl DownlinkCaptureMode {
    pub const fn for_policy(streaming_active: bool, output_mode: AudioOutputMode) -> Self {
        if !streaming_active {
            return Self::Disabled;
        }
        match output_mode {
            AudioOutputMode::Pc => Self::Disabled,
            AudioOutputMode::Both => Self::MonitorDefaultSink,
            AudioOutputMode::Hmd => Self::IsolatedVirtualSink,
        }
    }
}

// =============================================================================
// 纯逻辑双向音频处理原语（确定性单测，零 PipeWire 守护进程依赖）
// =============================================================================

/// 将任意长度（任意 PipeWire quantum 或分片）48kHz 立体声 `s16le` PCM 输入精确切分为固定 `1,920 B` 帧。
#[derive(Clone, Debug, Default)]
pub struct PcmFrameChunker {
    buf: Vec<u8>,
}

impl PcmFrameChunker {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(AUDIO_PCM_10MS_BYTES * 2),
        }
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// 推入任意长度字节块，产出全部完整的 `1,920 B` 10ms 音频帧，尾部不足一帧的字节保留至下次调用。
    pub fn push_and_extract_frames(&mut self, input: &[u8]) -> Vec<Vec<u8>> {
        if input.is_empty() {
            return Vec::new();
        }
        self.buf.extend_from_slice(input);
        let full_frames = self.buf.len() / AUDIO_PCM_10MS_BYTES;
        if full_frames == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(full_frames);
        let consume_bytes = full_frames * AUDIO_PCM_10MS_BYTES;
        for chunk in self.buf[..consume_bytes]
            .as_chunks::<AUDIO_PCM_10MS_BYTES>()
            .0
        {
            out.push(chunk.to_vec());
        }
        self.buf.drain(..consume_bytes);
        out
    }
}

/// 静音门控判定结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SilenceGateDecision {
    /// 当前帧含有效声音或处于静音尾音保持窗口内，应立即下发。
    Send,
    /// 处于持续静音期，暂停向无线链路发包以节省带宽。
    SuppressSilence,
}

/// 下行音频静音门控（带滞回尾音保持，避免语音字尾截断爆音，一旦出现非静音立即零延迟恢复）。
#[derive(Clone, Debug)]
pub struct SilenceGate {
    peak_threshold: i16,
    hangover_frames: u32,
    remaining_hangover: u32,
    active: bool,
}

impl Default for SilenceGate {
    fn default() -> Self {
        Self::new(
            DEFAULT_SILENCE_PEAK_THRESHOLD_I16,
            DEFAULT_SILENCE_HANGOVER_FRAMES,
        )
    }
}

impl SilenceGate {
    pub const fn new(peak_threshold: i16, hangover_frames: u32) -> Self {
        Self {
            peak_threshold: if peak_threshold < 0 {
                0
            } else {
                peak_threshold
            },
            hangover_frames,
            remaining_hangover: 0,
            active: false,
        }
    }

    pub const fn is_active(&self) -> bool {
        self.active
    }

    pub fn reset(&mut self) {
        self.remaining_hangover = 0;
        self.active = false;
    }

    /// 检测单帧 `s16le` PCM 的峰值绝对幅度是否超过静音门限。
    pub fn frame_has_signal(&self, pcm_s16le: &[u8]) -> bool {
        let threshold = i32::from(self.peak_threshold);
        for sample_bytes in pcm_s16le.as_chunks::<2>().0 {
            let sample = i16::from_le_bytes(*sample_bytes);
            if i32::from(sample).abs() > threshold {
                return true;
            }
        }
        false
    }

    pub fn evaluate_frame(&mut self, pcm_s16le: &[u8]) -> SilenceGateDecision {
        if self.frame_has_signal(pcm_s16le) {
            self.active = true;
            self.remaining_hangover = self.hangover_frames;
            SilenceGateDecision::Send
        } else if self.remaining_hangover > 0 {
            self.remaining_hangover -= 1;
            if self.remaining_hangover == 0 {
                self.active = false;
            }
            SilenceGateDecision::Send
        } else {
            self.active = false;
            SilenceGateDecision::SuppressSilence
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DownlinkPipelineStats {
    pub captured_chunks: u64,
    pub extracted_10ms_frames: u64,
    pub sent_frames: u64,
    pub suppressed_silence_frames: u64,
    pub dropped_mode_chunks: u64,
}

/// PC → 头显下行音频切帧与静音/模式门控纯状态机。
#[derive(Clone, Debug)]
pub struct DownlinkAudioPipeline {
    streaming_active: bool,
    output_mode: AudioOutputMode,
    chunker: PcmFrameChunker,
    silence_gate: SilenceGate,
    stats: DownlinkPipelineStats,
}

impl Default for DownlinkAudioPipeline {
    fn default() -> Self {
        Self::new()
    }
}

impl DownlinkAudioPipeline {
    pub fn new() -> Self {
        Self {
            streaming_active: false,
            output_mode: AudioOutputMode::Both,
            chunker: PcmFrameChunker::new(),
            silence_gate: SilenceGate::default(),
            stats: DownlinkPipelineStats::default(),
        }
    }

    pub const fn stats(&self) -> DownlinkPipelineStats {
        self.stats
    }

    pub const fn is_streaming_active(&self) -> bool {
        self.streaming_active
    }

    pub const fn output_mode(&self) -> AudioOutputMode {
        self.output_mode
    }

    pub const fn capture_mode(&self) -> DownlinkCaptureMode {
        DownlinkCaptureMode::for_policy(self.streaming_active, self.output_mode)
    }

    pub const fn should_send_to_headset(&self) -> bool {
        !matches!(self.capture_mode(), DownlinkCaptureMode::Disabled)
    }

    pub fn set_streaming_active(&mut self, active: bool) {
        if self.streaming_active != active {
            self.streaming_active = active;
            if !active {
                self.chunker.clear();
                self.silence_gate.reset();
            }
        }
    }

    pub fn set_output_mode(&mut self, output_mode: AudioOutputMode) {
        if self.output_mode != output_mode {
            self.output_mode = output_mode;
            if matches!(output_mode, AudioOutputMode::Pc) {
                self.chunker.clear();
                self.silence_gate.reset();
            }
        }
    }

    pub fn reset(&mut self) {
        self.streaming_active = false;
        self.chunker.clear();
        self.silence_gate.reset();
    }

    /// 消费采集到的任意长度 PC PCM，在允许模式下切分为精确 `1,920 B` 帧并执行静音门控。
    pub fn process_captured_pcm(&mut self, pcm_s16le: &[u8]) -> Vec<Vec<u8>> {
        if pcm_s16le.is_empty() {
            return Vec::new();
        }
        self.stats.captured_chunks = self.stats.captured_chunks.saturating_add(1);
        if !self.should_send_to_headset() {
            self.chunker.clear();
            self.silence_gate.reset();
            self.stats.dropped_mode_chunks = self.stats.dropped_mode_chunks.saturating_add(1);
            return Vec::new();
        }
        let frames = self.chunker.push_and_extract_frames(pcm_s16le);
        let mut ready = Vec::with_capacity(frames.len());
        for frame in frames {
            self.stats.extracted_10ms_frames = self.stats.extracted_10ms_frames.saturating_add(1);
            match self.silence_gate.evaluate_frame(&frame) {
                SilenceGateDecision::Send => {
                    self.stats.sent_frames = self.stats.sent_frames.saturating_add(1);
                    ready.push(frame);
                }
                SilenceGateDecision::SuppressSilence => {
                    self.stats.suppressed_silence_frames =
                        self.stats.suppressed_silence_frames.saturating_add(1);
                }
            }
        }
        ready
    }
}
