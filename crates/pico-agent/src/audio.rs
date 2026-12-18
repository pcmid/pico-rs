use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pico_protocol::config::{
    AudioOutputMode, DEFAULT_AUDIO_MIC_VOLUME_PCT, clamp_audio_mic_volume_pct,
};
use pico_protocol::frame::encode_mux_frame_bytes;
use pipewire as pw;
use pipewire::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pipewire::spa::pod::Pod;
use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::utils::Direction;

use crate::connection_slot::ConnId;
use crate::media_gate::MediaSessionGate;
use crate::protocol_session::MediaOutboundItem;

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
const VIRTUAL_MIC_RING_MAX_BYTES: usize = AUDIO_PCM_10MS_BYTES * 12;
/// 新建 HMD 虚拟 Sink 后等待 WirePlumber 完成节点扫描的延迟时长。
const HMD_ROUTE_APPLY_DELAY: Duration = Duration::from_millis(80);
/// 退出 PipeWire 工作线程前等待 `default.audio.sink` 恢复写操作经 `core.sync(0)` 服务端确认的兜底超时。
const HMD_RESTORE_SYNC_QUIT_TIMEOUT: Duration = Duration::from_millis(200);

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

// =============================================================================
// 音频底层 I/O 抽象与真实 PipeWire 双向后端
// =============================================================================

/// 音频底层 I/O 抽象（生产环境通过 `pipewire` crate 对接本机 PipeWire 守护进程，测试环境注入内存探针后端）。
pub trait AudioIoBackend: Send + fmt::Debug {
    fn is_available(&self) -> bool;
    fn stop_streams(&mut self);

    fn downlink_capture_mode(&self) -> DownlinkCaptureMode {
        DownlinkCaptureMode::Disabled
    }

    fn is_virtual_mic_active(&self) -> bool {
        false
    }

    /// 配置 PC → 头显下行音频采集流（`Disabled` / `MonitorDefaultSink` / `IsolatedVirtualSink`）。
    fn configure_downlink_capture(
        &mut self,
        _mode: DownlinkCaptureMode,
        _pcm_tx: Option<tokio::sync::mpsc::Sender<PcmFrame10ms>>,
    ) -> Result<(), AudioError> {
        Ok(())
    }

    /// 配置头显麦克风 → 本机 PipeWire 虚拟麦克风源（`Audio/Source`）的生命周期与静音状态。
    fn configure_virtual_mic(&mut self, _active: bool, _muted: bool) -> Result<(), AudioError> {
        Ok(())
    }

    /// 将已施加增益的头显麦克风 `s16le` PCM 推入虚拟麦克风播放队列。
    fn push_virtual_mic_pcm(&mut self, _pcm_s16le: &[u8]) -> Result<(), AudioError> {
        Ok(())
    }

    /// 立即清空虚拟麦克风缓冲并进入静音态，确保停流/关麦/断连后零旧语音残留。
    fn flush_virtual_mic(&mut self) {}
}

/// 构造 PipeWire SPA 48kHz / 2ch / S16LE（FL, FR）音频格式 Pod 字节流。
pub fn build_pipewire_48khz_s16le_pod() -> Result<Vec<u8>, AudioError> {
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::S16LE);
    audio_info.set_rate(AUDIO_SAMPLE_RATE_HZ);
    audio_info.set_channels(u32::from(AUDIO_CHANNELS));
    let mut position = [0u32; pw::spa::param::audio::MAX_CHANNELS];
    position[0] = pw::spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = pw::spa::sys::SPA_AUDIO_CHANNEL_FR;
    audio_info.set_position(position);

    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: pw::spa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };

    let bytes = PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map_err(|err| {
        AudioError::Backend(format!(
            "failed to serialize PipeWire 48kHz format pod: {err:?}"
        ))
    })?
    .0
    .into_inner();
    Ok(bytes)
}

/// 运行时动态探测本机 PipeWire 守护进程是否可达（不硬编码声卡或桌面环境）。
pub fn probe_pipewire_runtime_available() -> bool {
    if !pipewire_socket_path().is_some_and(|p| p.exists()) {
        return false;
    }
    pw::init();
    let Ok(mainloop) = pw::main_loop::MainLoopBox::new(None) else {
        return false;
    };
    let Ok(context) = pw::context::ContextBox::new(mainloop.loop_(), None) else {
        return false;
    };
    context.connect(None).is_ok()
}

fn pipewire_socket_path() -> Option<PathBuf> {
    let remote = std::env::var_os("PIPEWIRE_REMOTE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("pipewire-0"));
    if remote.is_absolute() {
        return Some(remote);
    }
    let dir = std::env::var_os("PIPEWIRE_RUNTIME_DIR")
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))
        .map(PathBuf::from)?;
    Some(dir.join(remote))
}

fn push_bounded_pcm(ring: &mut VecDeque<u8>, pcm: &[u8], max_cap: usize) {
    if pcm.is_empty() || max_cap < AUDIO_FRAME_STRIDE_BYTES {
        return;
    }
    if pcm.len() >= max_cap {
        ring.clear();
        let keep_start = pcm.len() - max_cap;
        let aligned_start =
            keep_start.div_ceil(AUDIO_FRAME_STRIDE_BYTES) * AUDIO_FRAME_STRIDE_BYTES;
        if aligned_start < pcm.len() {
            ring.extend(&pcm[aligned_start..]);
        }
        return;
    }
    let projected = ring.len() + pcm.len();
    if projected > max_cap {
        let drop_n = projected - max_cap;
        let aligned_drop = drop_n.div_ceil(AUDIO_FRAME_STRIDE_BYTES) * AUDIO_FRAME_STRIDE_BYTES;
        for _ in 0..aligned_drop.min(ring.len()) {
            let _ = ring.pop_front();
        }
    }
    ring.extend(pcm);
}

/// 从有界 PCM 环形缓冲非阻塞读取一周期音频帧：
/// - `enabled == false`（未授权或静音）、缓冲不足或实时回调遇到锁竞争时，剩余/整段一律填零输出纯静音；
/// - 返回实际从环形缓冲拷贝的非静音字节数（保证按 `AUDIO_FRAME_STRIDE_BYTES` 帧步长对齐）。
pub fn fill_pcm_from_ring_nonblocking(
    dst: &mut [u8],
    enabled: bool,
    ring: &Mutex<VecDeque<u8>>,
) -> usize {
    let target_frames = dst.len() / AUDIO_FRAME_STRIDE_BYTES;
    let target_bytes = target_frames * AUDIO_FRAME_STRIDE_BYTES;
    if target_bytes == 0 {
        return 0;
    }
    if !enabled {
        dst[..target_bytes].fill(0);
        return 0;
    }
    if let Ok(mut q) = ring.try_lock() {
        let avail_frames = q.len() / AUDIO_FRAME_STRIDE_BYTES;
        let copy_bytes = avail_frames.min(target_frames) * AUDIO_FRAME_STRIDE_BYTES;
        for slot in dst.iter_mut().take(copy_bytes) {
            *slot = q.pop_front().unwrap_or(0);
        }
        if copy_bytes < target_bytes {
            dst[copy_bytes..target_bytes].fill(0);
        }
        copy_bytes
    } else {
        // 实时回调绝不阻塞等待互斥锁，锁竞争时直接填零输出一帧纯静音。
        dst[..target_bytes].fill(0);
        0
    }
}

/// HMD 独占虚拟 Sink 瞬态 `default.audio.sink` 路由状态机。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HmdRoutePhase {
    /// 未处于 HMD 瞬态虚拟 Sink 路由状态。
    Idle,
    /// 已进入 HMD 独占模式，等待虚拟 Sink 就绪及 `default` metadata 绑定并完成初始属性同步。
    PendingBind,
    /// 已向服务端发送将 `default.audio.sink` 切向 `pico-headset-audio` 的请求，等待服务端回推确认。
    Requested { saved_sink: Option<String> },
    /// 已收到服务端 `default.audio.sink` 包含 `pico-headset-audio` 的回推确认。
    Confirmed { saved_sink: Option<String> },
    /// 进入 `Confirmed` 之后外部（用户或系统）将 `default.audio.sink` 切到了其他真实设备，
    /// 退出 HMD 模式时不再覆盖用户的新选择。
    ExternallyOverridden,
}

/// 路由状态机产生的瞬态 `default.audio.sink` metadata 操作指令。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HmdMetadataAction {
    /// 无需写 metadata。
    None,
    /// 仅设置瞬态运行键 `default.audio.sink` 指向 `pico-headset-audio`（绝不触碰持久化 `default.configured.audio.sink`）。
    SetVirtualSink(String),
    /// 恢复瞬态 `default.audio.sink` 为先前外部设备（`Some(json)` 写回，`None` 删除瞬态键）。
    RestoreSink(Option<String>),
}

/// HMD 瞬态默认输出路由纯状态机（支持无 PipeWire daemon 环境的确定性单测）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HmdRouteTracker {
    phase: HmdRoutePhase,
    metadata_bound: bool,
    initial_sink_synced: bool,
    pending_virtual_sink_ready: bool,
    current_default_sink: Option<String>,
    last_external_default_sink: Option<String>,
    /// 同模式替换通道重建虚拟 Sink 期间保留的原外部 `saved_sink`，防止断开旧虚拟 Sink 瞬间的回推覆盖原保存设备。
    preserved_saved_sink: Option<Option<String>>,
}

impl Default for HmdRouteTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl HmdRouteTracker {
    pub fn new() -> Self {
        Self {
            phase: HmdRoutePhase::Idle,
            metadata_bound: false,
            initial_sink_synced: false,
            pending_virtual_sink_ready: false,
            current_default_sink: None,
            last_external_default_sink: None,
            preserved_saved_sink: None,
        }
    }

    pub fn phase(&self) -> &HmdRoutePhase {
        &self.phase
    }

    pub const fn is_metadata_bound(&self) -> bool {
        self.metadata_bound
    }

    pub const fn is_initial_sink_synced(&self) -> bool {
        self.initial_sink_synced
    }

    pub fn current_default_sink(&self) -> Option<&str> {
        self.current_default_sink.as_deref()
    }

    pub fn last_external_default_sink(&self) -> Option<&str> {
        self.last_external_default_sink.as_deref()
    }

    /// `default` metadata 全局对象刚完成绑定，等待紧随其后的 `core.sync(0)` 读完初始 `default.audio.sink`。
    pub fn on_metadata_bound(&mut self) {
        self.metadata_bound = true;
        self.initial_sink_synced = false;
    }

    /// 初始 `core.sync(0)` `done` 到达（初始 `default.audio.sink` 回推已全部投递完成）。
    /// 若此前 HMD 虚拟 Sink 已就绪但因 `default` metadata 延迟绑定而挂起，则立即补切。
    pub fn on_metadata_initial_sync_done(&mut self, is_hmd_mode: bool) -> HmdMetadataAction {
        self.initial_sink_synced = true;
        if is_hmd_mode && self.pending_virtual_sink_ready {
            self.try_apply_virtual_sink_route()
        } else {
            HmdMetadataAction::None
        }
    }

    /// 收到 PipeWire `default` metadata 的 `subject=0, key="default.audio.sink"` 属性事件。
    pub fn on_default_sink_property(&mut self, value: Option<&str>) {
        let owned = value.map(str::to_owned);
        let is_virtual = value.is_some_and(|v| v.contains(PIPEWIRE_VIRTUAL_SINK_NODE_NAME));
        self.current_default_sink = owned.clone();

        if !is_virtual {
            match owned {
                Some(external) => {
                    self.last_external_default_sink = Some(external);
                }
                None if !matches!(
                    self.phase,
                    HmdRoutePhase::Requested { .. } | HmdRoutePhase::Confirmed { .. }
                ) =>
                {
                    self.last_external_default_sink = None;
                }
                None => {}
            }
        }

        match &self.phase {
            HmdRoutePhase::Requested { saved_sink } => {
                if is_virtual {
                    self.phase = HmdRoutePhase::Confirmed {
                        saved_sink: saved_sink.clone(),
                    };
                }
                // 确认前延迟到达的旧 `default.audio.sink` 事件保留在 `Requested` 状态，
                // 绝不覆盖 `saved_sink`，也不误判为用户手动切走。
            }
            HmdRoutePhase::Confirmed { .. } => {
                if !is_virtual {
                    self.phase = HmdRoutePhase::ExternallyOverridden;
                }
            }
            HmdRoutePhase::Idle
            | HmdRoutePhase::PendingBind
            | HmdRoutePhase::ExternallyOverridden => {}
        }
    }

    /// 刚进入 HMD 独占虚拟 Sink 模式（等待 80 ms WirePlumber 扫描后触发 `on_virtual_sink_ready`）。
    pub fn on_enter_hmd_mode(&mut self) {
        self.pending_virtual_sink_ready = false;
        if matches!(
            self.phase,
            HmdRoutePhase::Idle | HmdRoutePhase::ExternallyOverridden
        ) {
            self.phase = HmdRoutePhase::PendingBind;
        }
    }

    /// `IsolatedVirtualSink` 同模式替换 `pcm_tx` 重建虚拟 Sink 流前调用：
    /// 保留已进入 `Requested` / `Confirmed` 时保存的原外部 `saved_sink` 并退回 `PendingBind`，
    /// 既防止旧流断开瞬间 WirePlumber 回切被误判为 `ExternallyOverridden`，又确保新流就绪后重发路由。
    pub fn on_recreate_hmd_virtual_sink(&mut self) {
        self.pending_virtual_sink_ready = false;
        match std::mem::replace(&mut self.phase, HmdRoutePhase::PendingBind) {
            HmdRoutePhase::Requested { saved_sink } | HmdRoutePhase::Confirmed { saved_sink } => {
                self.preserved_saved_sink = Some(saved_sink);
            }
            HmdRoutePhase::PendingBind => {}
            HmdRoutePhase::Idle | HmdRoutePhase::ExternallyOverridden => {
                self.preserved_saved_sink = None;
            }
        }
    }

    /// HMD 虚拟 Sink 预热定时器到期：若 `default` metadata 已绑定并完成初始 sync 则立即切流，
    /// 否则保持 `PendingBind` 与就绪标记，等待 `on_metadata_initial_sync_done` 立即补切。
    pub fn on_virtual_sink_ready(&mut self, is_hmd_mode: bool) -> HmdMetadataAction {
        if !is_hmd_mode {
            self.pending_virtual_sink_ready = false;
            return HmdMetadataAction::None;
        }
        self.pending_virtual_sink_ready = true;
        if matches!(self.phase, HmdRoutePhase::Idle) {
            self.phase = HmdRoutePhase::PendingBind;
        }
        self.try_apply_virtual_sink_route()
    }

    fn try_apply_virtual_sink_route(&mut self) -> HmdMetadataAction {
        if self.phase != HmdRoutePhase::PendingBind
            || !self.pending_virtual_sink_ready
            || !self.metadata_bound
            || !self.initial_sink_synced
        {
            return HmdMetadataAction::None;
        }
        let saved_sink = self
            .preserved_saved_sink
            .take()
            .unwrap_or_else(|| self.last_external_default_sink.clone());
        let target_json = format!(r#"{{"name":"{PIPEWIRE_VIRTUAL_SINK_NODE_NAME}"}}"#);
        self.phase = HmdRoutePhase::Requested { saved_sink };
        HmdMetadataAction::SetVirtualSink(target_json)
    }

    /// 离开 HMD 模式或退出工作线程前尝试恢复先前的瞬态 `default.audio.sink`。
    /// - `Requested`、`Confirmed` 及携带 `preserved_saved_sink` 的同模式重建过渡期均发出恢复请求；
    /// - `ExternallyOverridden` / 普通 `PendingBind` / `Idle` 不发写操作，不覆盖用户新选设备。
    pub fn restore_if_routed(&mut self) -> HmdMetadataAction {
        self.pending_virtual_sink_ready = false;
        let preserved = self.preserved_saved_sink.take();
        let prev = std::mem::replace(&mut self.phase, HmdRoutePhase::Idle);
        match prev {
            HmdRoutePhase::Requested { saved_sink } | HmdRoutePhase::Confirmed { saved_sink } => {
                HmdMetadataAction::RestoreSink(saved_sink)
            }
            HmdRoutePhase::PendingBind if preserved.is_some() => {
                HmdMetadataAction::RestoreSink(preserved.unwrap_or(None))
            }
            HmdRoutePhase::Idle
            | HmdRoutePhase::PendingBind
            | HmdRoutePhase::ExternallyOverridden => HmdMetadataAction::None,
        }
    }
}

/// 收到 `Quit` 时是否需要等待服务端 `core.sync(0)` `done` 确认后再退出主循环。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitFlushDecision {
    /// 无需等待未确认的 metadata 恢复写操作，可立即 `mainloop.quit()`。
    QuitNow,
    /// 存在尚未被服务端确认的 `default.audio.sink` 恢复写操作，需等待 `core.done` 或短超时兜底。
    WaitForSync,
}

/// 追踪 `default.audio.sink` 恢复写操作的 `core.sync(0)` 服务端确认状态。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreFlushTracker {
    pending_restore_sync_seq: Option<i32>,
    quit_waiting_for_sync: bool,
}

impl RestoreFlushTracker {
    pub const fn new() -> Self {
        Self {
            pending_restore_sync_seq: None,
            quit_waiting_for_sync: false,
        }
    }

    pub const fn has_pending_restore_sync(&self) -> bool {
        self.pending_restore_sync_seq.is_some()
    }

    pub const fn is_waiting_for_quit(&self) -> bool {
        self.quit_waiting_for_sync
    }

    /// 发出恢复 `default.audio.sink` 的 `set_property` 后紧跟 `core.sync(0)`，记录待确认的 seq。
    pub fn on_restore_sync_started(&mut self, seq: i32) {
        self.pending_restore_sync_seq = Some(seq);
    }

    /// 收到 `core` `done(PW_ID_CORE, seq)` 事件；若满足挂起的退出等待，返回 `true` 通知调用方立即 `mainloop.quit()`。
    pub fn on_core_done(&mut self, seq: i32) -> bool {
        if self.pending_restore_sync_seq == Some(seq) {
            self.pending_restore_sync_seq = None;
            if self.quit_waiting_for_sync {
                self.quit_waiting_for_sync = false;
                return true;
            }
        }
        false
    }

    /// 收到 `PwWorkerCommand::Quit` 时决策：存在未确认恢复 sync 则挂起等待，否则立退。
    pub fn on_quit_requested(&mut self) -> QuitFlushDecision {
        if self.pending_restore_sync_seq.is_some() {
            self.quit_waiting_for_sync = true;
            QuitFlushDecision::WaitForSync
        } else {
            self.quit_waiting_for_sync = false;
            QuitFlushDecision::QuitNow
        }
    }

    /// 退出等待超时兜底：清理状态并返回 `true` 通知调用方强制 `mainloop.quit()`。
    pub fn on_quit_timeout(&mut self) -> bool {
        if self.quit_waiting_for_sync {
            self.quit_waiting_for_sync = false;
            self.pending_restore_sync_seq = None;
            true
        } else {
            false
        }
    }
}

/// PipeWire `RT_PROCESS` 回调内定长 `1,920 B` 切帧发送器：全程仅做栈数组拷贝与 `try_send`，
/// 零堆分配（无 `.to_vec()`）且零 `Mutex` 加锁。
#[inline]
pub fn push_rt_pcm_slice_to_10ms_channel(
    pending: &mut PcmFrame10ms,
    pending_len: &mut usize,
    mut src: &[u8],
    tx: &tokio::sync::mpsc::Sender<PcmFrame10ms>,
) {
    while !src.is_empty() {
        if *pending_len == 0 && src.len() >= PCM_FRAME_BYTES_10MS {
            let mut frame = [0u8; PCM_FRAME_BYTES_10MS];
            frame.copy_from_slice(&src[..PCM_FRAME_BYTES_10MS]);
            let _ = tx.try_send(frame);
            src = &src[PCM_FRAME_BYTES_10MS..];
        } else {
            let need = PCM_FRAME_BYTES_10MS - *pending_len;
            let take = need.min(src.len());
            pending[*pending_len..*pending_len + take].copy_from_slice(&src[..take]);
            *pending_len += take;
            src = &src[take..];
            if *pending_len == PCM_FRAME_BYTES_10MS {
                let _ = tx.try_send(*pending);
                *pending_len = 0;
            }
        }
    }
}

#[derive(Clone, Debug)]
enum PwWorkerCommand {
    ConfigureDownlink {
        mode: DownlinkCaptureMode,
        pcm_tx: Option<tokio::sync::mpsc::Sender<PcmFrame10ms>>,
    },
    ConfigureVirtualMic {
        active: bool,
    },
    Quit,
}

struct ActiveStream {
    // Rust 按字段声明顺序 drop：先注销 listener，再销毁 StreamRc。
    _listener: pw::stream::StreamListener<()>,
    stream: pw::stream::StreamRc,
}

struct BoundDefaultMetadata {
    _listener: pw::metadata::MetadataListener,
    metadata: pw::metadata::Metadata,
}

struct HmdRoutingState {
    default_metadata: Option<BoundDefaultMetadata>,
    tracker: HmdRouteTracker,
}

impl HmdRoutingState {
    fn new() -> Self {
        Self {
            default_metadata: None,
            tracker: HmdRouteTracker::new(),
        }
    }

    /// 执行状态机产出的 metadata 操作；返回 `true` 表示确实发出了恢复 `default.audio.sink` 的写操作。
    fn execute_action(&self, action: HmdMetadataAction) -> bool {
        match action {
            HmdMetadataAction::None => false,
            HmdMetadataAction::SetVirtualSink(target_json) => {
                if let Some(meta) = self.default_metadata.as_ref() {
                    // 仅修改瞬态运行键 `default.audio.sink`，绝不触碰持久化用户配置 `default.configured.audio.sink`。
                    meta.metadata.set_property(
                        0,
                        "default.audio.sink",
                        Some("Spa:String:JSON"),
                        Some(&target_json),
                    );
                    tracing::info!(
                        virtual_sink = PIPEWIRE_VIRTUAL_SINK_NODE_NAME,
                        "routed transient PipeWire default.audio.sink to virtual headset sink for HMD-only mode"
                    );
                }
                false
            }
            HmdMetadataAction::RestoreSink(saved_sink) => {
                if let Some(meta) = self.default_metadata.as_ref() {
                    match saved_sink {
                        Some(prev_json) => {
                            meta.metadata.set_property(
                                0,
                                "default.audio.sink",
                                Some("Spa:String:JSON"),
                                Some(&prev_json),
                            );
                        }
                        None => {
                            meta.metadata
                                .set_property(0, "default.audio.sink", None, None);
                        }
                    }
                    tracing::info!(
                        "restored transient PipeWire default.audio.sink after leaving HMD-only audio mode"
                    );
                    true
                } else {
                    false
                }
            }
        }
    }
}

fn schedule_restore_sync(
    core: &pw::core::CoreRc,
    restore_flush: &Rc<RefCell<RestoreFlushTracker>>,
) {
    match core.sync(0) {
        Ok(seq) => {
            restore_flush
                .borrow_mut()
                .on_restore_sync_started(seq.seq());
        }
        Err(err) => {
            tracing::warn!(
                ?err,
                "failed to issue PipeWire core.sync(0) after restoring default.audio.sink"
            );
        }
    }
}

struct PwWorkerHandle {
    cmd_tx: pw::channel::Sender<PwWorkerCommand>,
    mic_ring: Arc<Mutex<VecDeque<u8>>>,
    mic_muted: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl Drop for PwWorkerHandle {
    fn drop(&mut self) {
        self.mic_muted.store(true, Ordering::Release);
        if let Ok(mut q) = self.mic_ring.lock() {
            q.clear();
        }
        let _ = self.cmd_tx.send(PwWorkerCommand::Quit);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
        self.running.store(false, Ordering::Release);
    }
}

#[cfg(test)]
type TestWorkerSpawner = Arc<
    dyn Fn(
            Arc<MediaSessionGate>,
            Arc<Mutex<VecDeque<u8>>>,
            Arc<AtomicBool>,
        ) -> Result<PwWorkerHandle, AudioError>
        + Send
        + Sync,
>;

/// 基于 `pipewire` crate 的 48kHz / 2ch / s16le 真实双向 PCM 音频后端。
///
/// - 构造阶段仅保存门禁引用，绝不提前创建流或触碰宿主机默认音频设备；
/// - 仅在授权活跃串流期间按需启动 PipeWire 主循环线程：
///   - 下行 `Both` 模式：创建监听默认 Sink Monitor 的捕获流（本机外放正常）；
///   - 下行 `Hmd` 模式：创建临时虚拟 `Audio/Sink`（`PICO Headset Audio`）并仅调整瞬态 `default.audio.sink`，切换模式/停流/Drop 时自动恢复并销毁；
///   - 上行麦克风：创建虚拟 `Audio/Source`（`PICO Headset Microphone`），绝不强改系统默认麦克风；
/// - 在无 PipeWire 守护进程的无头/离线测试环境中优雅返回不可用，不崩溃。
pub struct PipeWireAudioBackend {
    media_gate: Arc<MediaSessionGate>,
    worker: Option<PwWorkerHandle>,
    downlink_mode: DownlinkCaptureMode,
    active_downlink_tx: Option<tokio::sync::mpsc::Sender<PcmFrame10ms>>,
    virtual_mic_active: bool,
    mic_muted: Arc<AtomicBool>,
    mic_ring: Arc<Mutex<VecDeque<u8>>>,
    #[cfg(test)]
    test_worker_spawner: Option<TestWorkerSpawner>,
}

impl fmt::Debug for PipeWireAudioBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipeWireAudioBackend")
            .field("worker_active", &self.has_live_worker())
            .field("downlink_mode", &self.downlink_mode)
            .field("virtual_mic_active", &self.virtual_mic_active)
            .field("mic_muted", &self.mic_muted.load(Ordering::Relaxed))
            .finish()
    }
}

impl PipeWireAudioBackend {
    pub fn new(media_gate: Arc<MediaSessionGate>) -> Self {
        Self {
            media_gate,
            worker: None,
            downlink_mode: DownlinkCaptureMode::Disabled,
            active_downlink_tx: None,
            virtual_mic_active: false,
            mic_muted: Arc::new(AtomicBool::new(true)),
            mic_ring: Arc::new(Mutex::new(VecDeque::with_capacity(
                AUDIO_PCM_10MS_BYTES * 8,
            ))),
            #[cfg(test)]
            test_worker_spawner: None,
        }
    }

    #[cfg(test)]
    fn new_with_test_spawner(
        media_gate: Arc<MediaSessionGate>,
        spawner: TestWorkerSpawner,
    ) -> Self {
        let mut backend = Self::new(media_gate);
        backend.test_worker_spawner = Some(spawner);
        backend
    }

    fn has_live_worker(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|w| w.running.load(Ordering::Acquire))
    }

    /// 检查已缓存工作线程是否已退出；若已退出则回收旧句柄，保留期望的 `downlink_mode` / `virtual_mic_active` 供重建恢复。
    fn reap_dead_worker_if_exited(&mut self) -> bool {
        if self
            .worker
            .as_ref()
            .is_some_and(|w| !w.running.load(Ordering::Acquire))
        {
            tracing::warn!(
                prev_downlink = ?self.downlink_mode,
                prev_virtual_mic = self.virtual_mic_active,
                "PipeWire audio worker thread exited unexpectedly; scheduling worker rebuild and stream resync"
            );
            self.worker = None;
            return true;
        }
        false
    }

    fn spawn_worker(&self) -> Result<PwWorkerHandle, AudioError> {
        #[cfg(test)]
        if let Some(spawner) = &self.test_worker_spawner {
            return spawner(
                Arc::clone(&self.media_gate),
                Arc::clone(&self.mic_ring),
                Arc::clone(&self.mic_muted),
            );
        }
        if !pipewire_socket_path().is_some_and(|p| p.exists()) {
            return Err(AudioError::Backend(
                "PipeWire runtime socket not detected; cannot start 48kHz audio stream".to_owned(),
            ));
        }
        spawn_pipewire_worker(
            Arc::clone(&self.media_gate),
            Arc::clone(&self.mic_ring),
            Arc::clone(&self.mic_muted),
        )
    }

    /// 确保工作线程存活；若为新建/崩溃后重建工作线程，一次性将期望的 `downlink_mode` 与 `virtual_mic_active` 全量同步下发，
    /// 并返回 `(worker, freshly_spawned)`。
    fn ensure_worker_synced(&mut self) -> Result<(&mut PwWorkerHandle, bool), AudioError> {
        self.reap_dead_worker_if_exited();
        let mut freshly_spawned = false;
        if self.worker.is_none() {
            let handle = self.spawn_worker()?;
            if self.downlink_mode != DownlinkCaptureMode::Disabled {
                handle
                    .cmd_tx
                    .send(PwWorkerCommand::ConfigureDownlink {
                        mode: self.downlink_mode,
                        pcm_tx: self.active_downlink_tx.clone(),
                    })
                    .map_err(|_| {
                        AudioError::Backend("PipeWire downlink capture channel closed".to_owned())
                    })?;
            }
            if self.virtual_mic_active {
                handle
                    .cmd_tx
                    .send(PwWorkerCommand::ConfigureVirtualMic { active: true })
                    .map_err(|_| {
                        AudioError::Backend("PipeWire virtual mic channel closed".to_owned())
                    })?;
            }
            self.worker = Some(handle);
            freshly_spawned = true;
        }
        let worker = self.worker.as_mut().ok_or_else(|| {
            AudioError::Backend("PipeWire audio worker thread is not ready".to_owned())
        })?;
        Ok((worker, freshly_spawned))
    }

    fn maybe_shutdown_idle_worker(&mut self) {
        if self.downlink_mode == DownlinkCaptureMode::Disabled && !self.virtual_mic_active {
            self.worker = None;
        }
    }
}

impl Drop for PipeWireAudioBackend {
    fn drop(&mut self) {
        self.stop_streams();
    }
}

impl AudioIoBackend for PipeWireAudioBackend {
    fn is_available(&self) -> bool {
        probe_pipewire_runtime_available()
    }

    fn downlink_capture_mode(&self) -> DownlinkCaptureMode {
        if self.has_live_worker() {
            self.downlink_mode
        } else {
            DownlinkCaptureMode::Disabled
        }
    }

    fn is_virtual_mic_active(&self) -> bool {
        self.has_live_worker() && self.virtual_mic_active
    }

    fn stop_streams(&mut self) {
        self.downlink_mode = DownlinkCaptureMode::Disabled;
        self.active_downlink_tx = None;
        self.virtual_mic_active = false;
        self.flush_virtual_mic();
        self.worker = None;
    }

    fn configure_downlink_capture(
        &mut self,
        mode: DownlinkCaptureMode,
        pcm_tx: Option<tokio::sync::mpsc::Sender<PcmFrame10ms>>,
    ) -> Result<(), AudioError> {
        self.reap_dead_worker_if_exited();
        if mode == DownlinkCaptureMode::Disabled {
            let was_active = self.downlink_mode != DownlinkCaptureMode::Disabled;
            self.downlink_mode = DownlinkCaptureMode::Disabled;
            self.active_downlink_tx = None;
            if was_active && let Some(worker) = &self.worker {
                let _ = worker.cmd_tx.send(PwWorkerCommand::ConfigureDownlink {
                    mode: DownlinkCaptureMode::Disabled,
                    pcm_tx: None,
                });
            }
            self.maybe_shutdown_idle_worker();
            return Ok(());
        }

        let same_tx = match (&self.active_downlink_tx, &pcm_tx) {
            (Some(a), Some(b)) => a.same_channel(b),
            (None, None) => true,
            _ => false,
        };
        let prev_mode = self.downlink_mode;
        self.downlink_mode = mode;
        self.active_downlink_tx = pcm_tx.clone();

        if self.has_live_worker() && prev_mode == mode && same_tx {
            return Ok(());
        }

        let (worker, freshly_spawned) = self.ensure_worker_synced()?;
        if !freshly_spawned {
            worker
                .cmd_tx
                .send(PwWorkerCommand::ConfigureDownlink { mode, pcm_tx })
                .map_err(|_| {
                    AudioError::Backend("PipeWire downlink capture channel closed".to_owned())
                })?;
        }
        Ok(())
    }

    fn configure_virtual_mic(&mut self, active: bool, muted: bool) -> Result<(), AudioError> {
        self.reap_dead_worker_if_exited();
        self.mic_muted.store(muted || !active, Ordering::Release);
        if (muted || !active)
            && let Ok(mut q) = self.mic_ring.lock()
        {
            q.clear();
        }
        if !active {
            let was_active = self.virtual_mic_active;
            self.virtual_mic_active = false;
            if was_active && let Some(worker) = &self.worker {
                let _ = worker
                    .cmd_tx
                    .send(PwWorkerCommand::ConfigureVirtualMic { active: false });
            }
            self.maybe_shutdown_idle_worker();
            return Ok(());
        }

        let prev_active = self.virtual_mic_active;
        self.virtual_mic_active = true;
        if prev_active && self.has_live_worker() {
            return Ok(());
        }

        let (worker, freshly_spawned) = self.ensure_worker_synced()?;
        if !freshly_spawned {
            worker
                .cmd_tx
                .send(PwWorkerCommand::ConfigureVirtualMic { active: true })
                .map_err(|_| {
                    AudioError::Backend("PipeWire virtual mic channel closed".to_owned())
                })?;
        }
        Ok(())
    }

    fn push_virtual_mic_pcm(&mut self, pcm_s16le: &[u8]) -> Result<(), AudioError> {
        if self.mic_muted.load(Ordering::Acquire) || pcm_s16le.is_empty() {
            return Ok(());
        }
        if let Ok(mut q) = self.mic_ring.lock() {
            push_bounded_pcm(&mut q, pcm_s16le, VIRTUAL_MIC_RING_MAX_BYTES);
        }
        Ok(())
    }

    fn flush_virtual_mic(&mut self) {
        self.mic_muted.store(true, Ordering::Release);
        if let Ok(mut q) = self.mic_ring.lock() {
            q.clear();
        }
    }
}

fn spawn_pipewire_worker(
    media_gate: Arc<MediaSessionGate>,
    mic_ring: Arc<Mutex<VecDeque<u8>>>,
    mic_muted: Arc<AtomicBool>,
) -> Result<PwWorkerHandle, AudioError> {
    let format_pod_bytes = build_pipewire_48khz_s16le_pod()?;
    let (cmd_tx, cmd_rx) = pw::channel::channel::<PwWorkerCommand>();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let running = Arc::new(AtomicBool::new(true));
    let running_thread = Arc::clone(&running);
    let mic_ring_thread = Arc::clone(&mic_ring);
    let mic_muted_thread = Arc::clone(&mic_muted);

    let join_handle = thread::Builder::new()
        .name("pico-pw-audio".to_owned())
        .spawn(move || {
            pw::init();
            let mainloop = match pw::main_loop::MainLoopRc::new(None) {
                Ok(m) => m,
                Err(err) => {
                    running_thread.store(false, Ordering::Release);
                    let _ =
                        ready_tx.send(Err(format!("failed to create PipeWire MainLoop: {err}")));
                    return;
                }
            };
            let context = match pw::context::ContextRc::new(&mainloop, None) {
                Ok(c) => c,
                Err(err) => {
                    running_thread.store(false, Ordering::Release);
                    let _ = ready_tx.send(Err(format!("failed to create PipeWire Context: {err}")));
                    return;
                }
            };
            let core = match context.connect_rc(None) {
                Ok(c) => c,
                Err(err) => {
                    running_thread.store(false, Ordering::Release);
                    let _ = ready_tx.send(Err(format!("failed to connect PipeWire Core: {err}")));
                    return;
                }
            };

            let hmd_routing = Rc::new(RefCell::new(HmdRoutingState::new()));
            let downlink_mode_state = Rc::new(RefCell::new(DownlinkCaptureMode::Disabled));
            let metadata_init_sync_seq: Rc<RefCell<Option<i32>>> = Rc::new(RefCell::new(None));
            let restore_flush = Rc::new(RefCell::new(RestoreFlushTracker::new()));
            let quit_sync_deadline: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));

            // 监听 core `done` 事件：
            // 1) 确认 `default` metadata 绑定后的初始属性全量投递完毕，若有挂起的 HMD 切流则立即补切；
            // 2) 确认退出前 `default.audio.sink` 恢复写操作已被 PipeWire 服务端接收后再退出主循环。
            let core_done_meta_seq = Rc::clone(&metadata_init_sync_seq);
            let core_done_routing = Rc::clone(&hmd_routing);
            let core_done_mode = Rc::clone(&downlink_mode_state);
            let core_done_flush = Rc::clone(&restore_flush);
            let core_done_quit_deadline = Rc::clone(&quit_sync_deadline);
            let ml_done = mainloop.clone();
            let _core_listener = core
                .add_listener_local()
                .done(move |id, seq| {
                    if id != pw::core::PW_ID_CORE {
                        return;
                    }
                    let seq_i32 = seq.seq();
                    if *core_done_meta_seq.borrow() == Some(seq_i32) {
                        *core_done_meta_seq.borrow_mut() = None;
                        let is_hmd =
                            *core_done_mode.borrow() == DownlinkCaptureMode::IsolatedVirtualSink;
                        let action = core_done_routing
                            .borrow_mut()
                            .tracker
                            .on_metadata_initial_sync_done(is_hmd);
                        let _ = core_done_routing.borrow().execute_action(action);
                    }
                    if core_done_flush.borrow_mut().on_core_done(seq_i32) {
                        *core_done_quit_deadline.borrow_mut() = None;
                        ml_done.quit();
                    }
                })
                .register();

            let registry_opt = core.get_registry_rc().ok();
            let _registry_listener = registry_opt.as_ref().map(|registry| {
                let reg_clone = registry.clone();
                let core_reg = core.clone();
                let routing_ref = Rc::clone(&hmd_routing);
                let meta_seq_ref = Rc::clone(&metadata_init_sync_seq);
                let mode_ref = Rc::clone(&downlink_mode_state);
                registry
                    .add_listener_local()
                    .global(move |global| {
                        if global.type_ != pw::types::ObjectType::Metadata {
                            return;
                        }
                        let is_default_meta = global
                            .props
                            .as_ref()
                            .and_then(|p| p.get("metadata.name"))
                            .is_some_and(|name| name == "default");
                        if !is_default_meta {
                            return;
                        }
                        let Ok(metadata) = reg_clone.bind::<pw::metadata::Metadata, _>(global)
                        else {
                            return;
                        };
                        let routing_cb = Rc::clone(&routing_ref);
                        let listener = metadata
                            .add_listener_local()
                            .property(move |subject, key, _type, value| {
                                if subject == 0 && key == Some("default.audio.sink") {
                                    routing_cb
                                        .borrow_mut()
                                        .tracker
                                        .on_default_sink_property(value);
                                }
                                0
                            })
                            .register();
                        {
                            let mut routing = routing_ref.borrow_mut();
                            routing.default_metadata = Some(BoundDefaultMetadata {
                                _listener: listener,
                                metadata,
                            });
                            routing.tracker.on_metadata_bound();
                        }
                        match core_reg.sync(0) {
                            Ok(seq) => {
                                *meta_seq_ref.borrow_mut() = Some(seq.seq());
                            }
                            Err(_) => {
                                let is_hmd =
                                    *mode_ref.borrow() == DownlinkCaptureMode::IsolatedVirtualSink;
                                let action = routing_ref
                                    .borrow_mut()
                                    .tracker
                                    .on_metadata_initial_sync_done(is_hmd);
                                let _ = routing_ref.borrow().execute_action(action);
                            }
                        }
                    })
                    .register()
            });

            let downlink_slot: Rc<RefCell<Option<ActiveStream>>> = Rc::new(RefCell::new(None));
            let virtual_mic_slot: Rc<RefCell<Option<ActiveStream>>> = Rc::new(RefCell::new(None));

            // 一次性延迟截止时间：
            // 1) HMD 虚拟 Sink 创建并经 WirePlumber 扫描后触发瞬态 `default.audio.sink` 路由；
            // 2) `Quit` 等待恢复 `core.sync(0)` 确认的 200 ms 兜底超时防卡死。
            let hmd_route_deadline: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
            let timer_mode = Rc::clone(&downlink_mode_state);
            let timer_routing = Rc::clone(&hmd_routing);
            let timer_hmd_deadline = Rc::clone(&hmd_route_deadline);
            let timer_quit_deadline = Rc::clone(&quit_sync_deadline);
            let timer_flush = Rc::clone(&restore_flush);
            let ml_timer = mainloop.clone();
            let lifecycle_timer = mainloop.loop_().add_timer(move |_| {
                let now = Instant::now();
                let hmd_due = timer_hmd_deadline
                    .borrow()
                    .is_some_and(|deadline| now >= deadline);
                if hmd_due {
                    *timer_hmd_deadline.borrow_mut() = None;
                    let is_hmd = *timer_mode.borrow() == DownlinkCaptureMode::IsolatedVirtualSink;
                    let action = timer_routing
                        .borrow_mut()
                        .tracker
                        .on_virtual_sink_ready(is_hmd);
                    let _ = timer_routing.borrow().execute_action(action);
                }
                let quit_due = timer_quit_deadline
                    .borrow()
                    .is_some_and(|deadline| now >= deadline);
                if quit_due {
                    *timer_quit_deadline.borrow_mut() = None;
                    if timer_flush.borrow_mut().on_quit_timeout() {
                        tracing::warn!(
                            "timed out waiting for PipeWire core.sync confirmation after default.audio.sink restore; exiting audio loop"
                        );
                        ml_timer.quit();
                    }
                }
            });
            let _ = lifecycle_timer.update_timer(
                Some(Duration::from_millis(20)),
                Some(Duration::from_millis(20)),
            );

            let ml_quit = mainloop.clone();
            let core_cmd = core.clone();
            let downlink_cmd = Rc::clone(&downlink_slot);
            let downlink_mode_cmd = Rc::clone(&downlink_mode_state);
            let virtual_mic_cmd = Rc::clone(&virtual_mic_slot);
            let routing_cmd = Rc::clone(&hmd_routing);
            let hmd_deadline_cmd = Rc::clone(&hmd_route_deadline);
            let quit_deadline_cmd = Rc::clone(&quit_sync_deadline);
            let flush_cmd = Rc::clone(&restore_flush);
            let gate_root = Arc::clone(&media_gate);

            let _cmd_attached = cmd_rx.attach(mainloop.loop_(), move |cmd| match cmd {
                PwWorkerCommand::ConfigureDownlink { mode, pcm_tx } => {
                    let prev_mode = *downlink_mode_cmd.borrow();
                    if prev_mode == mode && mode == DownlinkCaptureMode::Disabled {
                        return;
                    }
                    let same_mode_hmd_rebuild = prev_mode
                        == DownlinkCaptureMode::IsolatedVirtualSink
                        && mode == DownlinkCaptureMode::IsolatedVirtualSink;
                    if prev_mode != mode || same_mode_hmd_rebuild {
                        *hmd_deadline_cmd.borrow_mut() = None;
                    }
                    // 切出 HMD 独占虚拟 Sink（或同模式传入空通道停流）前立即恢复瞬态 default.audio.sink 并挂接 core.sync(0) 刷写确认。
                    if prev_mode == DownlinkCaptureMode::IsolatedVirtualSink
                        && (mode != DownlinkCaptureMode::IsolatedVirtualSink || pcm_tx.is_none())
                    {
                        let action = routing_cmd.borrow_mut().tracker.restore_if_routed();
                        if routing_cmd.borrow().execute_action(action) {
                            schedule_restore_sync(&core_cmd, &flush_cmd);
                        }
                    } else if same_mode_hmd_rebuild {
                        // 在断开旧虚拟 Sink 前先把状态机切回保留 `saved_sink` 的 `PendingBind`，
                        // 避免旧 Sink 销毁引发的回切属性事件将状态误标为 `ExternallyOverridden`。
                        routing_cmd
                            .borrow_mut()
                            .tracker
                            .on_recreate_hmd_virtual_sink();
                    }
                    if let Some(old) = downlink_cmd.borrow_mut().take() {
                        let _ = old.stream.disconnect();
                    }
                    *downlink_mode_cmd.borrow_mut() = if pcm_tx.is_some() {
                        mode
                    } else {
                        DownlinkCaptureMode::Disabled
                    };

                    match (mode, pcm_tx) {
                        (DownlinkCaptureMode::Disabled, _) | (_, None) => {}
                        (DownlinkCaptureMode::MonitorDefaultSink, Some(tx)) => {
                            if let Some(active) = create_downlink_monitor_stream(
                                &core_cmd,
                                &format_pod_bytes,
                                tx,
                                Arc::clone(&gate_root),
                            ) {
                                *downlink_cmd.borrow_mut() = Some(active);
                                tracing::info!(
                                    "started PipeWire downlink monitor capture stream (mode=Both)"
                                );
                            }
                        }
                        (DownlinkCaptureMode::IsolatedVirtualSink, Some(tx)) => {
                            if let Some(active) = create_downlink_virtual_sink_stream(
                                &core_cmd,
                                &format_pod_bytes,
                                tx,
                                Arc::clone(&gate_root),
                            ) {
                                *downlink_cmd.borrow_mut() = Some(active);
                                if !same_mode_hmd_rebuild {
                                    routing_cmd.borrow_mut().tracker.on_enter_hmd_mode();
                                }
                                // 首次进入或同模式替换通道重建虚拟 Sink 后，均需等待 WirePlumber 扫描完新节点再设瞬态默认输出。
                                *hmd_deadline_cmd.borrow_mut() =
                                    Some(Instant::now() + HMD_ROUTE_APPLY_DELAY);
                                tracing::info!(
                                    sink = PIPEWIRE_VIRTUAL_SINK_NODE_NAME,
                                    "started PipeWire virtual Audio/Sink capture stream (mode=Hmd)"
                                );
                            } else {
                                *downlink_mode_cmd.borrow_mut() = DownlinkCaptureMode::Disabled;
                                let action = routing_cmd.borrow_mut().tracker.restore_if_routed();
                                if routing_cmd.borrow().execute_action(action) {
                                    schedule_restore_sync(&core_cmd, &flush_cmd);
                                }
                            }
                        }
                    }
                }
                PwWorkerCommand::ConfigureVirtualMic { active } => {
                    if !active {
                        if let Some(mic) = virtual_mic_cmd.borrow_mut().take() {
                            let _ = mic.stream.disconnect();
                            tracing::info!(
                                node = PIPEWIRE_VIRTUAL_MIC_NODE_NAME,
                                "stopped PipeWire virtual headset microphone source"
                            );
                        }
                        return;
                    }
                    if virtual_mic_cmd.borrow().is_some() {
                        return;
                    }
                    if let Some(mic) = create_virtual_mic_source_stream(
                        &core_cmd,
                        &format_pod_bytes,
                        Arc::clone(&mic_ring_thread),
                        Arc::clone(&mic_muted_thread),
                        Arc::clone(&gate_root),
                    ) {
                        *virtual_mic_cmd.borrow_mut() = Some(mic);
                        tracing::info!(
                            node = PIPEWIRE_VIRTUAL_MIC_NODE_NAME,
                            "started PipeWire virtual headset microphone Audio/Source"
                        );
                    }
                }
                PwWorkerCommand::Quit => {
                    *hmd_deadline_cmd.borrow_mut() = None;
                    let action = routing_cmd.borrow_mut().tracker.restore_if_routed();
                    let restored_now = routing_cmd.borrow().execute_action(action);
                    if let Some(s) = downlink_cmd.borrow_mut().take() {
                        let _ = s.stream.disconnect();
                    }
                    if let Some(s) = virtual_mic_cmd.borrow_mut().take() {
                        let _ = s.stream.disconnect();
                    }
                    *downlink_mode_cmd.borrow_mut() = DownlinkCaptureMode::Disabled;
                    if restored_now {
                        schedule_restore_sync(&core_cmd, &flush_cmd);
                    }
                    match flush_cmd.borrow_mut().on_quit_requested() {
                        QuitFlushDecision::QuitNow => {
                            *quit_deadline_cmd.borrow_mut() = None;
                            ml_quit.quit();
                        }
                        QuitFlushDecision::WaitForSync => {
                            *quit_deadline_cmd.borrow_mut() =
                                Some(Instant::now() + HMD_RESTORE_SYNC_QUIT_TIMEOUT);
                        }
                    }
                }
            });

            let _ = ready_tx.send(Ok(()));
            mainloop.run();

            // 主循环退出兜底清理，确保宿主机音频路由零残留。
            let fallback_action = hmd_routing.borrow_mut().tracker.restore_if_routed();
            let _ = hmd_routing.borrow().execute_action(fallback_action);
            if let Some(s) = downlink_slot.borrow_mut().take() {
                let _ = s.stream.disconnect();
            }
            if let Some(s) = virtual_mic_slot.borrow_mut().take() {
                let _ = s.stream.disconnect();
            }
            running_thread.store(false, Ordering::Release);
        })
        .map_err(|err| {
            AudioError::Backend(format!("failed to spawn PipeWire worker thread: {err}"))
        })?;

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(PwWorkerHandle {
            cmd_tx,
            mic_ring,
            mic_muted,
            running,
            join_handle: Some(join_handle),
        }),
        Ok(Err(msg)) => {
            let _ = join_handle.join();
            Err(AudioError::Backend(msg))
        }
        Err(_) => {
            let _ = join_handle.join();
            Err(AudioError::Backend(
                "PipeWire worker thread exited abnormally during initialization".to_owned(),
            ))
        }
    }
}

fn create_downlink_monitor_stream(
    core: &pw::core::CoreRc,
    format_pod_bytes: &[u8],
    pcm_tx: tokio::sync::mpsc::Sender<PcmFrame10ms>,
    media_gate: Arc<MediaSessionGate>,
) -> Option<ActiveStream> {
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        *pw::keys::APP_NAME => "pico-agent",
        *pw::keys::NODE_NAME => "pico-downlink-capture",
        *pw::keys::NODE_DESCRIPTION => "PICO Audio Capture",
        *pw::keys::STREAM_CAPTURE_SINK => "true",
        *pw::keys::AUDIO_CHANNELS => "2",
        "audio.position" => "[ FL FR ]",
        *pw::keys::NODE_LATENCY => "480/48000",
    };
    let stream = pw::stream::StreamRc::new(core.clone(), "pico-downlink-capture", props).ok()?;
    let mut pending = [0u8; PCM_FRAME_BYTES_10MS];
    let mut pending_len = 0usize;
    let listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, _| {
            let Some(mut pw_buf) = stream.dequeue_buffer() else {
                return;
            };
            if media_gate.current_authorized_gen() == 0 {
                pending_len = 0;
                return;
            }
            let datas = pw_buf.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let size = data.chunk().size() as usize;
            let offset = data.chunk().offset() as usize;
            if let Some(slice) = data.data()
                && offset.saturating_add(size) <= slice.len()
                && size > 0
            {
                push_rt_pcm_slice_to_10ms_channel(
                    &mut pending,
                    &mut pending_len,
                    &slice[offset..offset + size],
                    &pcm_tx,
                );
            }
        })
        .register()
        .ok()?;
    let flags = pw::stream::StreamFlags::AUTOCONNECT
        | pw::stream::StreamFlags::MAP_BUFFERS
        | pw::stream::StreamFlags::RT_PROCESS;
    if let Some(pod) = Pod::from_bytes(format_pod_bytes) {
        let mut params = [pod];
        if let Err(err) = stream.connect(Direction::Input, None, flags, &mut params) {
            tracing::warn!(
                ?err,
                "failed to connect PipeWire downlink monitor capture stream"
            );
            return None;
        }
    }
    Some(ActiveStream {
        _listener: listener,
        stream,
    })
}

fn create_downlink_virtual_sink_stream(
    core: &pw::core::CoreRc,
    format_pod_bytes: &[u8],
    pcm_tx: tokio::sync::mpsc::Sender<PcmFrame10ms>,
    media_gate: Arc<MediaSessionGate>,
) -> Option<ActiveStream> {
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CLASS => "Audio/Sink",
        *pw::keys::APP_NAME => "pico-agent",
        *pw::keys::NODE_NAME => PIPEWIRE_VIRTUAL_SINK_NODE_NAME,
        *pw::keys::NODE_DESCRIPTION => PIPEWIRE_VIRTUAL_SINK_NODE_DESC,
        *pw::keys::NODE_VIRTUAL => "true",
        *pw::keys::NODE_ALWAYS_PROCESS => "true",
        *pw::keys::AUDIO_CHANNELS => "2",
        "audio.position" => "[ FL FR ]",
        *pw::keys::NODE_LATENCY => "480/48000",
    };
    let stream =
        pw::stream::StreamRc::new(core.clone(), PIPEWIRE_VIRTUAL_SINK_NODE_NAME, props).ok()?;
    let mut pending = [0u8; PCM_FRAME_BYTES_10MS];
    let mut pending_len = 0usize;
    let listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, _| {
            let Some(mut pw_buf) = stream.dequeue_buffer() else {
                return;
            };
            if media_gate.current_authorized_gen() == 0 {
                pending_len = 0;
                return;
            }
            let datas = pw_buf.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let size = data.chunk().size() as usize;
            let offset = data.chunk().offset() as usize;
            if let Some(slice) = data.data()
                && offset.saturating_add(size) <= slice.len()
                && size > 0
            {
                push_rt_pcm_slice_to_10ms_channel(
                    &mut pending,
                    &mut pending_len,
                    &slice[offset..offset + size],
                    &pcm_tx,
                );
            }
        })
        .register()
        .ok()?;
    let flags = pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS;
    if let Some(pod) = Pod::from_bytes(format_pod_bytes) {
        let mut params = [pod];
        if let Err(err) = stream.connect(Direction::Input, None, flags, &mut params) {
            tracing::warn!(
                ?err,
                "failed to connect PipeWire virtual Audio/Sink downlink stream"
            );
            return None;
        }
    }
    Some(ActiveStream {
        _listener: listener,
        stream,
    })
}

fn create_virtual_mic_source_stream(
    core: &pw::core::CoreRc,
    format_pod_bytes: &[u8],
    mic_ring: Arc<Mutex<VecDeque<u8>>>,
    mic_muted: Arc<AtomicBool>,
    media_gate: Arc<MediaSessionGate>,
) -> Option<ActiveStream> {
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CLASS => "Audio/Source",
        *pw::keys::APP_NAME => "pico-agent",
        *pw::keys::NODE_NAME => PIPEWIRE_VIRTUAL_MIC_NODE_NAME,
        *pw::keys::NODE_DESCRIPTION => PIPEWIRE_VIRTUAL_MIC_NODE_DESC,
        *pw::keys::NODE_VIRTUAL => "true",
        *pw::keys::AUDIO_CHANNELS => "2",
        "audio.position" => "[ FL FR ]",
        *pw::keys::NODE_LATENCY => "480/48000",
        // 优先级低于常规物理麦克风，遵守不强行篡改宿主机默认麦克风约定。
        *pw::keys::PRIORITY_SESSION => "500",
    };
    let stream =
        pw::stream::StreamRc::new(core.clone(), PIPEWIRE_VIRTUAL_MIC_NODE_NAME, props).ok()?;
    let listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, _| {
            // 使用 dequeue_raw_buffer 读取 pw_buffer->requested，确保单周期精确产出当前图 quantum 帧数。
            let raw_buf = unsafe { stream.dequeue_raw_buffer() };
            if raw_buf.is_null() {
                return;
            }
            unsafe {
                let spa_buf = (*raw_buf).buffer;
                if !spa_buf.is_null() && (*spa_buf).n_datas > 0 && !(*spa_buf).datas.is_null() {
                    let spa_data = &mut *(*spa_buf).datas;
                    if !spa_data.data.is_null() && spa_data.maxsize > 0 {
                        let max_frames = (spa_data.maxsize as usize) / AUDIO_FRAME_STRIDE_BYTES;
                        let req_frames = (*raw_buf).requested as usize;
                        let target_frames = if req_frames > 0 {
                            req_frames.min(max_frames)
                        } else {
                            AUDIO_PCM_10MS_FRAMES.min(max_frames)
                        };
                        let target_bytes = target_frames * AUDIO_FRAME_STRIDE_BYTES;
                        let dst = std::slice::from_raw_parts_mut(
                            spa_data.data.cast::<u8>(),
                            target_bytes,
                        );

                        let enabled = media_gate.current_authorized_gen() != 0
                            && !mic_muted.load(Ordering::Acquire);
                        let _ = fill_pcm_from_ring_nonblocking(dst, enabled, &mic_ring);

                        if !spa_data.chunk.is_null() {
                            (*spa_data.chunk).offset = 0;
                            (*spa_data.chunk).stride = AUDIO_FRAME_STRIDE_BYTES as i32;
                            (*spa_data.chunk).size = target_bytes as u32;
                        }
                        (*raw_buf).size = target_frames as u64;
                    }
                }
                stream.queue_raw_buffer(raw_buf);
            }
        })
        .register()
        .ok()?;

    // 虚拟麦克风源不设 AUTOCONNECT，等待录音/通话应用按需选择或链接，绝不强行劫持宿主机默认麦克风。
    let flags = pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS;
    if let Some(pod) = Pod::from_bytes(format_pod_bytes) {
        let mut params = [pod];
        if let Err(err) = stream.connect(Direction::Output, None, flags, &mut params) {
            tracing::warn!(
                ?err,
                "failed to connect PipeWire virtual Audio/Source microphone stream"
            );
            return None;
        }
    }
    Some(ActiveStream {
        _listener: listener,
        stream,
    })
}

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
            u8,
            tokio::sync::mpsc::Sender<MediaOutboundItem>,
        )>,
    ) {
        let Some((conn_id, session_gen, hmd_audio_ch, media_tx)) = target else {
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
                        match media_tx.try_send(MediaOutboundItem::Single(mux_bytes)) {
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
                ?err,
                ?desired_mode,
                "failed to configure PipeWire downlink capture for active streaming session"
            );
        }
        let mic_muted = !self.mic_enabled || self.mic_volume_pct == 0;
        if let Err(err) = self.backend.configure_virtual_mic(true, mic_muted) {
            tracing::warn!(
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

#[cfg(test)]
mod tests {
    use super::*;

    struct FakePwWorkerState {
        spawn_count: usize,
        fail_next_spawn: bool,
        commands_by_worker: Vec<Vec<PwWorkerCommand>>,
        running_flags: Vec<Arc<AtomicBool>>,
    }

    fn build_fake_pipewire_backend() -> (PipeWireAudioBackend, Arc<Mutex<FakePwWorkerState>>) {
        let gate = Arc::new(MediaSessionGate::new());
        let state = Arc::new(Mutex::new(FakePwWorkerState {
            spawn_count: 0,
            fail_next_spawn: false,
            commands_by_worker: Vec::new(),
            running_flags: Vec::new(),
        }));
        let state_spawner = Arc::clone(&state);
        let spawner: TestWorkerSpawner = Arc::new(move |_media_gate, mic_ring, mic_muted| {
            let worker_idx = {
                let mut st = state_spawner.lock().unwrap();
                if st.fail_next_spawn {
                    st.fail_next_spawn = false;
                    return Err(AudioError::Backend(
                        "simulated transient PipeWire spawn failure".to_owned(),
                    ));
                }
                let idx = st.spawn_count;
                st.spawn_count += 1;
                st.commands_by_worker.push(Vec::new());
                idx
            };

            pw::init();
            let (cmd_tx, cmd_rx) = pw::channel::channel::<PwWorkerCommand>();
            let running = Arc::new(AtomicBool::new(true));
            state_spawner
                .lock()
                .unwrap()
                .running_flags
                .push(Arc::clone(&running));

            let running_bg = Arc::clone(&running);
            let state_bg = Arc::clone(&state_spawner);
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
            let join_handle = thread::Builder::new()
                .name(format!("test-fake-pw-{worker_idx}"))
                .spawn(move || {
                    let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
                    let ml_quit = mainloop.clone();
                    let _attached = cmd_rx.attach(mainloop.loop_(), move |cmd| {
                        let is_quit = matches!(cmd, PwWorkerCommand::Quit);
                        state_bg.lock().unwrap().commands_by_worker[worker_idx].push(cmd);
                        if is_quit {
                            ml_quit.quit();
                        }
                    });
                    let running_timer = Arc::clone(&running_bg);
                    let ml_timer = mainloop.clone();
                    let watchdog = mainloop.loop_().add_timer(move |_| {
                        if !running_timer.load(Ordering::Acquire) {
                            ml_timer.quit();
                        }
                    });
                    let _ = watchdog.update_timer(
                        Some(Duration::from_millis(5)),
                        Some(Duration::from_millis(5)),
                    );
                    let _ = ready_tx.send(());
                    mainloop.run();
                    running_bg.store(false, Ordering::Release);
                })
                .unwrap();
            ready_rx.recv().unwrap();

            Ok(PwWorkerHandle {
                cmd_tx,
                mic_ring,
                mic_muted,
                running,
                join_handle: Some(join_handle),
            })
        });
        (
            PipeWireAudioBackend::new_with_test_spawner(gate, spawner),
            state,
        )
    }

    fn wait_for_worker_commands<F>(state: &Arc<Mutex<FakePwWorkerState>>, idx: usize, pred: F)
    where
        F: Fn(&[PwWorkerCommand]) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(cmds) = state.lock().unwrap().commands_by_worker.get(idx)
                && pred(cmds)
            {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!(
            "timed out waiting for worker #{idx} commands; observed={:?}",
            state.lock().unwrap().commands_by_worker.get(idx)
        );
    }

    #[test]
    fn pipewire_backend_same_channel_renegotiation_is_idempotent_and_rt_frames_are_fixed_size() {
        let (mut backend, state) = build_fake_pipewire_backend();

        let (tx1, mut rx1) = tokio::sync::mpsc::channel::<PcmFrame10ms>(64);
        backend
            .configure_downlink_capture(DownlinkCaptureMode::IsolatedVirtualSink, Some(tx1.clone()))
            .unwrap();
        wait_for_worker_commands(&state, 0, |cmds| {
            cmds.iter().any(|c| {
                matches!(
                    c,
                    PwWorkerCommand::ConfigureDownlink {
                        mode: DownlinkCaptureMode::IsolatedVirtualSink,
                        pcm_tx: Some(_),
                    }
                )
            })
        });

        // 模拟 RT_PROCESS 回调推入跨 quantum 切片（1000 B + 920 B + 1920 B）
        {
            let worker_tx = state.lock().unwrap().commands_by_worker[0]
                .iter()
                .find_map(|c| match c {
                    PwWorkerCommand::ConfigureDownlink { pcm_tx, .. } => pcm_tx.clone(),
                    _ => None,
                })
                .unwrap();
            let mut pending = [0u8; PCM_FRAME_BYTES_10MS];
            let mut pending_len = 0usize;
            push_rt_pcm_slice_to_10ms_channel(
                &mut pending,
                &mut pending_len,
                &[0x11u8; 1000],
                &worker_tx,
            );
            assert!(rx1.try_recv().is_err());
            push_rt_pcm_slice_to_10ms_channel(
                &mut pending,
                &mut pending_len,
                &[0x22u8; 920],
                &worker_tx,
            );
            let f1 = rx1.try_recv().unwrap();
            assert_eq!(&f1[..1000], &[0x11u8; 1000]);
            assert_eq!(&f1[1000..], &[0x22u8; 920]);
            push_rt_pcm_slice_to_10ms_channel(
                &mut pending,
                &mut pending_len,
                &[0x33u8; PCM_FRAME_BYTES_10MS],
                &worker_tx,
            );
            assert_eq!(rx1.try_recv().unwrap(), [0x33u8; PCM_FRAME_BYTES_10MS]);
        }

        // 同通道同模式重复重协商绝不重新下发 ConfigureDownlink 重建虚拟 Sink
        backend
            .configure_downlink_capture(DownlinkCaptureMode::IsolatedVirtualSink, Some(tx1))
            .unwrap();
        thread::sleep(Duration::from_millis(30));
        let st = state.lock().unwrap();
        assert_eq!(st.spawn_count, 1);
        let hmd_configures = st.commands_by_worker[0]
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    PwWorkerCommand::ConfigureDownlink {
                        mode: DownlinkCaptureMode::IsolatedVirtualSink,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(
            hmd_configures, 1,
            "same-mode same-channel renegotiation must never tear down and recreate PipeWire virtual sink"
        );
    }

    #[test]
    fn pipewire_backend_rebuilds_exited_worker_and_resyncs_active_streams() {
        let (mut backend, state) = build_fake_pipewire_backend();

        let (tx1, _rx1) = tokio::sync::mpsc::channel::<PcmFrame10ms>(8);
        backend
            .configure_downlink_capture(DownlinkCaptureMode::IsolatedVirtualSink, Some(tx1))
            .unwrap();
        backend.configure_virtual_mic(true, false).unwrap();
        wait_for_worker_commands(&state, 0, |cmds| cmds.len() >= 2);
        assert_eq!(state.lock().unwrap().spawn_count, 1);

        // 模拟 PipeWire 后台工作线程异常退出（running -> false）
        state.lock().unwrap().running_flags[0].store(false, Ordering::Release);
        thread::sleep(Duration::from_millis(25));
        assert!(!backend.has_live_worker());

        // 再次调用 configure_virtual_mic(true, false) 必须检测到已退出线程、重建 worker #1 并同时恢复下行与虚拟麦流
        backend.configure_virtual_mic(true, false).unwrap();
        wait_for_worker_commands(&state, 1, |cmds| {
            let has_downlink = cmds.iter().any(|c| {
                matches!(
                    c,
                    PwWorkerCommand::ConfigureDownlink {
                        mode: DownlinkCaptureMode::IsolatedVirtualSink,
                        pcm_tx: Some(_),
                    }
                )
            });
            let has_mic = cmds
                .iter()
                .any(|c| matches!(c, PwWorkerCommand::ConfigureVirtualMic { active: true }));
            has_downlink && has_mic
        });
        assert_eq!(state.lock().unwrap().spawn_count, 2);
        assert_eq!(
            backend.downlink_capture_mode(),
            DownlinkCaptureMode::IsolatedVirtualSink
        );
        assert!(backend.is_virtual_mic_active());

        // 模拟再次退出且首次重建瞬态失败，随后重试成功仍能完整恢复双流并带入新 sender
        state.lock().unwrap().running_flags[1].store(false, Ordering::Release);
        state.lock().unwrap().fail_next_spawn = true;
        thread::sleep(Duration::from_millis(25));
        let (tx2, mut rx2) = tokio::sync::mpsc::channel::<PcmFrame10ms>(8);
        assert!(
            backend
                .configure_downlink_capture(
                    DownlinkCaptureMode::IsolatedVirtualSink,
                    Some(tx2.clone()),
                )
                .is_err()
        );
        assert!(!backend.has_live_worker());

        backend
            .configure_downlink_capture(DownlinkCaptureMode::IsolatedVirtualSink, Some(tx2))
            .unwrap();
        wait_for_worker_commands(&state, 2, |cmds| {
            let has_downlink = cmds.iter().any(|c| {
                matches!(
                    c,
                    PwWorkerCommand::ConfigureDownlink {
                        mode: DownlinkCaptureMode::IsolatedVirtualSink,
                        pcm_tx: Some(_),
                    }
                )
            });
            let has_mic = cmds
                .iter()
                .any(|c| matches!(c, PwWorkerCommand::ConfigureVirtualMic { active: true }));
            has_downlink && has_mic
        });
        assert_eq!(state.lock().unwrap().spawn_count, 3);
        let worker_tx = state.lock().unwrap().commands_by_worker[2]
            .iter()
            .find_map(|c| match c {
                PwWorkerCommand::ConfigureDownlink { pcm_tx, .. } => pcm_tx.clone(),
                _ => None,
            })
            .unwrap();
        worker_tx.try_send([9u8; PCM_FRAME_BYTES_10MS]).unwrap();
        assert_eq!(rx2.try_recv().unwrap(), [9u8; PCM_FRAME_BYTES_10MS]);
    }

    #[test]
    fn hmd_route_tracker_preserves_saved_sink_across_same_mode_virtual_sink_recreate() {
        let mut tracker = HmdRouteTracker::new();
        tracker.on_metadata_bound();
        tracker.on_default_sink_property(Some(r#"{"name":"alsa_output.pci-speakers"}"#));
        assert_eq!(
            tracker.on_metadata_initial_sync_done(false),
            HmdMetadataAction::None
        );

        tracker.on_enter_hmd_mode();
        assert_eq!(
            tracker.on_virtual_sink_ready(true),
            HmdMetadataAction::SetVirtualSink(format!(
                r#"{{"name":"{PIPEWIRE_VIRTUAL_SINK_NODE_NAME}"}}"#
            ))
        );
        tracker.on_default_sink_property(Some(&format!(
            r#"{{"name":"{PIPEWIRE_VIRTUAL_SINK_NODE_NAME}"}}"#
        )));
        assert_eq!(
            tracker.phase(),
            &HmdRoutePhase::Confirmed {
                saved_sink: Some(r#"{"name":"alsa_output.pci-speakers"}"#.to_owned()),
            }
        );

        // 同模式替换 pcm_tx 重建虚拟 Sink：先进入保留 saved_sink 的 PendingBind，
        // 即使旧虚拟 Sink 断开瞬间收到临时回切或空值事件，也不会误判为 ExternallyOverridden 或冲掉原 saved_sink。
        tracker.on_recreate_hmd_virtual_sink();
        assert_eq!(tracker.phase(), &HmdRoutePhase::PendingBind);
        tracker.on_default_sink_property(None);
        assert_eq!(tracker.phase(), &HmdRoutePhase::PendingBind);

        // 新虚拟 Sink 80ms 预热完成后重新设路由，且仍携带最初保存的外部物理扬声器。
        assert_eq!(
            tracker.on_virtual_sink_ready(true),
            HmdMetadataAction::SetVirtualSink(format!(
                r#"{{"name":"{PIPEWIRE_VIRTUAL_SINK_NODE_NAME}"}}"#
            ))
        );
        assert_eq!(
            tracker.phase(),
            &HmdRoutePhase::Requested {
                saved_sink: Some(r#"{"name":"alsa_output.pci-speakers"}"#.to_owned()),
            }
        );
        assert_eq!(
            tracker.restore_if_routed(),
            HmdMetadataAction::RestoreSink(Some(
                r#"{"name":"alsa_output.pci-speakers"}"#.to_owned()
            ))
        );
    }
}
