use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use pipewire as pw;

use crate::media_gate::MediaSessionGate;

use super::pipeline::{
    AUDIO_PCM_10MS_BYTES, AudioError, DownlinkCaptureMode, PIPEWIRE_VIRTUAL_SINK_NODE_NAME,
    PcmFrame10ms, VIRTUAL_MIC_RING_MAX_BYTES,
};
use super::pipewire_worker::spawn_pipewire_worker;
use super::routing::{
    AudioIoBackend, HmdMetadataAction, HmdRouteTracker, RestoreFlushTracker, pipewire_socket_path,
    probe_pipewire_runtime_available, push_bounded_pcm,
};

#[derive(Clone, Debug)]
pub(super) enum PwWorkerCommand {
    ConfigureDownlink {
        mode: DownlinkCaptureMode,
        pcm_tx: Option<tokio::sync::mpsc::Sender<PcmFrame10ms>>,
    },
    ConfigureVirtualMic {
        active: bool,
    },
    Quit,
}

pub(super) struct ActiveStream {
    // Rust 按字段声明顺序 drop：先注销 listener，再销毁 StreamRc。
    pub(super) _listener: pw::stream::StreamListener<()>,
    pub(super) stream: pw::stream::StreamRc,
}

pub(super) struct BoundDefaultMetadata {
    pub(super) _listener: pw::metadata::MetadataListener,
    pub(super) metadata: pw::metadata::Metadata,
}

pub(super) struct HmdRoutingState {
    pub(super) default_metadata: Option<BoundDefaultMetadata>,
    pub(super) tracker: HmdRouteTracker,
}

impl HmdRoutingState {
    pub(super) fn new() -> Self {
        Self {
            default_metadata: None,
            tracker: HmdRouteTracker::new(),
        }
    }

    /// 执行状态机产出的 metadata 操作；返回 `true` 表示确实发出了恢复 `default.audio.sink` 的写操作。
    pub(super) fn execute_action(&self, action: HmdMetadataAction) -> bool {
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
                        target: super::LOG_TARGET,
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
                        target: super::LOG_TARGET,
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

pub(super) fn schedule_restore_sync(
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
                target: super::LOG_TARGET,
                ?err,
                "failed to issue PipeWire core.sync(0) after restoring default.audio.sink"
            );
        }
    }
}

pub(super) struct PwWorkerHandle {
    pub(super) cmd_tx: pw::channel::Sender<PwWorkerCommand>,
    pub(super) mic_ring: Arc<Mutex<VecDeque<u8>>>,
    pub(super) mic_muted: Arc<AtomicBool>,
    pub(super) running: Arc<AtomicBool>,
    pub(super) join_handle: Option<JoinHandle<()>>,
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
pub(super) type TestWorkerSpawner = Arc<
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
    pub(super) fn new_with_test_spawner(
        media_gate: Arc<MediaSessionGate>,
        spawner: TestWorkerSpawner,
    ) -> Self {
        let mut backend = Self::new(media_gate);
        backend.test_worker_spawner = Some(spawner);
        backend
    }

    pub(super) fn has_live_worker(&self) -> bool {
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
                target: super::LOG_TARGET,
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
