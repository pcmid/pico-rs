use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc as std_mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bytes::Bytes;
#[cfg(test)]
use pico_ipc::time::MonotonicNs;
use tokio::sync::{mpsc, watch};

use super::config::{CompletedOpenXrConsume, VrStereoEncodeConfig, WirelessStreamTelemetryUpdate};
use super::vr_loop::{VrStereoLoopContext, run_vr_stereo_worker_loop};
use crate::gpu_vulkan::VulkanGpuContext;
use crate::media_gate::MediaSessionGate;
use crate::openxr_ipc::SubmittedOpenXrFrame;
use crate::preprocess::{FramePreprocessPass, PreprocessOutputFormat, VideoColorRange};
use crate::protocol_session::{MediaOutboundItem, SendQueueMetrics};
use crate::tracking_ingest::VrRenderPoseSnapshot;
use crate::video_encoder::{VideoCodecProfile, VideoEncoderConfig, VulkanVideoBackend};

#[derive(Clone, Copy, Debug)]
pub struct VrStereoWorkerParams {
    pub session_gen: u64,
    pub media_epoch: u64,
    pub left_hmd_channel: u8,
    pub right_hmd_channel: u8,
    pub encode_config: VrStereoEncodeConfig,
    pub resolved_codec: VideoCodecProfile,
}

const VR_WORKER_FRAME_QUEUE_CAP: usize = 4;

struct VrFrameQueueState {
    frames: VecDeque<SubmittedOpenXrFrame>,
    sender_closed: bool,
    receiver_closed: bool,
}

pub(super) struct VrFrameQueue {
    state: Mutex<VrFrameQueueState>,
    cvar: Condvar,
}

impl VrFrameQueue {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(VrFrameQueueState {
                frames: VecDeque::with_capacity(VR_WORKER_FRAME_QUEUE_CAP),
                sender_closed: false,
                receiver_closed: false,
            }),
            cvar: Condvar::new(),
        }
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn try_push(&self, frame: SubmittedOpenXrFrame) -> Result<(), SubmittedOpenXrFrame> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.sender_closed
            || guard.receiver_closed
            || guard.frames.len() >= VR_WORKER_FRAME_QUEUE_CAP
        {
            return Err(frame);
        }
        guard.frames.push_back(frame);
        drop(guard);
        self.cvar.notify_one();
        Ok(())
    }

    fn close_sender(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.sender_closed {
            guard.sender_closed = true;
            drop(guard);
            self.cvar.notify_all();
        }
    }

    pub(super) fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<SubmittedOpenXrFrame, std_mpsc::RecvTimeoutError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(frame) = guard.frames.pop_front() {
            return Ok(frame);
        }
        if guard.sender_closed || guard.receiver_closed {
            return Err(std_mpsc::RecvTimeoutError::Disconnected);
        }
        let (mut guard, _) = self
            .cvar
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        if let Some(frame) = guard.frames.pop_front() {
            return Ok(frame);
        }
        if guard.sender_closed || guard.receiver_closed {
            return Err(std_mpsc::RecvTimeoutError::Disconnected);
        }
        Err(std_mpsc::RecvTimeoutError::Timeout)
    }

    pub(super) fn close_receiver_and_drain(&self) -> Vec<SubmittedOpenXrFrame> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.receiver_closed = true;
        guard.frames.drain(..).collect()
    }
}

pub(super) fn emit_completed_openxr_consume(
    complete_tx: &mpsc::Sender<CompletedOpenXrConsume>,
    session_id: u64,
    in_flight_slots: Vec<(u64, u32)>,
) {
    if in_flight_slots.is_empty() {
        return;
    }
    let mut pending = CompletedOpenXrConsume {
        session_id,
        in_flight_slots,
    };
    for _ in 0..50 {
        match complete_tx.try_send(pending) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => return,
            Err(mpsc::error::TrySendError::Full(msg)) => {
                pending = msg;
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
    tracing::warn!(
    target: super::LOG_TARGET,
        session_id,
        "vr_complete_tx remained full for 50ms while returning OpenXR swapchain slots"
    );
}

pub struct VrStereoWirelessWorker {
    frame_queue: Arc<VrFrameQueue>,
    exit_frames_tx: Option<std_mpsc::SyncSender<Vec<Bytes>>>,
    stop_flag: Arc<AtomicBool>,
    left_idr_flag: Arc<AtomicBool>,
    right_idr_flag: Arc<AtomicBool>,
    target_total_bitrate_kbps: Arc<AtomicU32>,
    draining_detached: bool,
    thread: Option<JoinHandle<()>>,
}

impl VrStereoWirelessWorker {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        gpu_ctx: Arc<VulkanGpuContext>,
        params: VrStereoWorkerParams,
        media_gate: Arc<MediaSessionGate>,
        outbound_tx: mpsc::Sender<MediaOutboundItem>,
        queue_metrics: Option<Arc<SendQueueMetrics>>,
        vr_pose_rx: watch::Receiver<VrRenderPoseSnapshot>,
        complete_tx: mpsc::Sender<CompletedOpenXrConsume>,
        telemetry_tx: mpsc::Sender<WirelessStreamTelemetryUpdate>,
    ) -> Result<Self, String> {
        let (effective_w, effective_h) = params.encode_config.effective_eye_extent();
        let (coded_w, coded_h) = params.encode_config.coded_eye_extent();
        let visible_extent = Some((effective_w, effective_h));
        let initial_total_kbps = params
            .encode_config
            .per_eye_bitrate_kbps()
            .saturating_mul(2);
        let per_eye_bps = u64::from(params.encode_config.per_eye_bitrate_kbps().max(500)) * 1_000;
        let fps = params.encode_config.refresh_rate.max(1);
        let fmt: PreprocessOutputFormat = params.resolved_codec.required_input_format();

        // 官方双端 VR 全链路统一采用 BT.709 Full Range（色彩空间与码流 VUI full_range=1 对齐）。
        let mut enc_cfg =
            VideoEncoderConfig::new(params.resolved_codec, coded_w, coded_h, fps, per_eye_bps)
                .with_color_range(VideoColorRange::Full);
        // S10 实测 VR 双目无限 GOP（仅首帧与收到对应眼 0xbd 0x01 时输出 IDR）
        enc_cfg.gop_size = 0;

        let left_encoder = VulkanVideoBackend::new(Arc::clone(&gpu_ctx), enc_cfg)
            .map_err(|err| format!("VR left-eye hardware encoder initialization failed: {err}"))?;
        let right_encoder = VulkanVideoBackend::new(Arc::clone(&gpu_ctx), enc_cfg)
            .map_err(|err| format!("VR right-eye hardware encoder initialization failed: {err}"))?;
        let mut left_preprocess =
            FramePreprocessPass::new(Arc::clone(&gpu_ctx), coded_w, coded_h, fmt).map_err(
                |err| format!("VR left-eye preprocess pipeline initialization failed: {err}"),
            )?;
        left_preprocess.set_color_range(VideoColorRange::Full);
        let mut right_preprocess =
            FramePreprocessPass::new(Arc::clone(&gpu_ctx), coded_w, coded_h, fmt).map_err(
                |err| format!("VR right-eye preprocess pipeline initialization failed: {err}"),
            )?;
        right_preprocess.set_color_range(VideoColorRange::Full);

        let frame_queue = Arc::new(VrFrameQueue::new());
        let (exit_frames_tx, exit_frames_rx) = std_mpsc::sync_channel::<Vec<Bytes>>(1);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let left_idr_flag = Arc::new(AtomicBool::new(false));
        let right_idr_flag = Arc::new(AtomicBool::new(false));
        let target_total_bitrate_kbps = Arc::new(AtomicU32::new(initial_total_kbps));

        let frame_queue_bg = Arc::clone(&frame_queue);
        let stop_bg = Arc::clone(&stop_flag);
        let left_idr_bg = Arc::clone(&left_idr_flag);
        let right_idr_bg = Arc::clone(&right_idr_flag);
        let target_total_bg = Arc::clone(&target_total_bitrate_kbps);

        let loop_ctx = VrStereoLoopContext {
            params,
            visible_extent,
            coded_w,
            coded_h,
            initial_total_kbps,
            left_encoder,
            right_encoder,
            left_preprocess,
            right_preprocess,
            frame_queue_bg,
            exit_frames_rx,
            stop_bg,
            left_idr_bg,
            right_idr_bg,
            target_total_bg,
            media_gate,
            outbound_tx,
            queue_metrics,
            vr_pose_rx,
            complete_tx,
            telemetry_tx,
        };

        let thread = thread::Builder::new()
            .name("pico-vr-stereo-stream".to_owned())
            .spawn(move || run_vr_stereo_worker_loop(loop_ctx))
            .map_err(|err| format!("failed to spawn VR stereo streaming thread: {err}"))?;

        Ok(Self {
            frame_queue,
            exit_frames_tx: Some(exit_frames_tx),
            stop_flag,
            left_idr_flag,
            right_idr_flag,
            target_total_bitrate_kbps,
            draining_detached: false,
            thread: Some(thread),
        })
    }

    /// 在线更新 VR 双目总目标码率（kbps），下一帧平滑按双目均分下发至左右眼编码器。
    pub fn update_total_bitrate_kbps(&self, total_kbps: u32) {
        self.target_total_bitrate_kbps
            .store(total_kbps.max(1_000), Ordering::Release);
    }

    /// 递交一帧 OpenXR 双目渲染帧；队列已满或工作线程已停收时返回原帧供调用方立即归还槽位，避免渲染死锁。
    #[allow(clippy::result_large_err)]
    pub fn try_submit_frame(
        &self,
        frame: SubmittedOpenXrFrame,
    ) -> Result<(), SubmittedOpenXrFrame> {
        if self.stop_flag.load(Ordering::Acquire) {
            return Err(frame);
        }
        self.frame_queue.try_push(frame)
    }

    pub fn request_eye_idr(&self, track_index: u8) {
        match track_index {
            0 => self.left_idr_flag.store(true, Ordering::Release),
            1 => self.right_idr_flag.store(true, Ordering::Release),
            _ => {
                self.left_idr_flag.store(true, Ordering::Release);
                self.right_idr_flag.store(true, Ordering::Release);
            }
        }
    }

    /// 优雅排空队列中已提交的最后帧后，在同一出站队列按序补发拆轨过渡帧并退出工作线程；
    /// 同时返回取消句柄供新桌面/VR 流启动或停流时随时截断后台排空线程。
    pub fn finish_draining_nonblocking(
        mut self,
        exit_frames: Vec<Bytes>,
    ) -> (Arc<AtomicBool>, Option<JoinHandle<()>>) {
        if !exit_frames.is_empty()
            && let Some(tx) = self.exit_frames_tx.take()
        {
            let _ = tx.try_send(exit_frames);
        }
        self.draining_detached = true;
        self.frame_queue.close_sender();
        (Arc::clone(&self.stop_flag), self.thread.take())
    }

    /// 通知工作线程退出并取出 `JoinHandle` 交由调用方异步回收，绝不阻塞 Tokio 主事件循环。
    pub fn stop_nonblocking(mut self) -> Option<JoinHandle<()>> {
        self.stop_flag.store(true, Ordering::Release);
        drop(self.exit_frames_tx.take());
        self.frame_queue.close_sender();
        self.thread.take()
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Release);
        drop(self.exit_frames_tx.take());
        self.frame_queue.close_sender();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    pub(crate) fn mock_saturated_for_test() -> Self {
        let frame_queue = Arc::new(VrFrameQueue::new());
        for i in 0..VR_WORKER_FRAME_QUEUE_CAP {
            let dummy = SubmittedOpenXrFrame {
                session_id: 0,
                display_time: MonotonicNs::from_raw_ns(i as i64 + 1),
                layers: Vec::new(),
                in_flight_slots: Vec::new(),
                vulkan_slots: Vec::new(),
                sync_fd: None,
            };
            assert!(frame_queue.try_push(dummy).is_ok());
        }
        Self {
            frame_queue,
            exit_frames_tx: None,
            stop_flag: Arc::new(AtomicBool::new(false)),
            left_idr_flag: Arc::new(AtomicBool::new(false)),
            right_idr_flag: Arc::new(AtomicBool::new(false)),
            target_total_bitrate_kbps: Arc::new(AtomicU32::new(60_000)),
            draining_detached: false,
            thread: None,
        }
    }
}

impl Drop for VrStereoWirelessWorker {
    fn drop(&mut self) {
        if !self.draining_detached {
            self.stop_flag.store(true, Ordering::Release);
            drop(self.exit_frames_tx.take());
        }
        self.frame_queue.close_sender();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}
