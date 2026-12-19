use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::sync::Mutex;

use pipewire as pw;
use pipewire::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pipewire::spa::pod::serialize::PodSerializer;

use super::pipeline::{
    AUDIO_CHANNELS, AUDIO_FRAME_STRIDE_BYTES, AUDIO_SAMPLE_RATE_HZ, AudioError,
    DownlinkCaptureMode, PCM_FRAME_BYTES_10MS, PIPEWIRE_VIRTUAL_SINK_NODE_NAME, PcmFrame10ms,
};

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

pub(super) fn pipewire_socket_path() -> Option<PathBuf> {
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

pub(super) fn push_bounded_pcm(ring: &mut VecDeque<u8>, pcm: &[u8], max_cap: usize) {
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
