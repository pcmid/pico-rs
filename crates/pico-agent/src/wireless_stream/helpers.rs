use std::collections::VecDeque;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ash::vk;
use bytes::Bytes;
use pico_protocol::media::{
    VideoFrameHeader, encode_video_mux_frame, snap_foveation_uv_for_render_dim,
};
use tokio::sync::mpsc;

use crate::media_gate::MediaSessionGate;
use crate::openxr_ipc::SubmittedOpenXrFrame;
use crate::preprocess::{PreprocessSourceRect, PreprocessTextureViewDesc};
use crate::protocol_session::{MediaOutboundItem, SendQueueMetrics};
use crate::tracking_ingest::VrRenderPoseSnapshot;
use crate::video_encoder::VideoEncoderBackend;

fn dup_owned_fd_cloexec(fd: &OwnedFd) -> Option<OwnedFd> {
    let raw = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if raw < 0 {
        None
    } else {
        Some(unsafe { OwnedFd::from_raw_fd(raw) })
    }
}

/// 当左眼存在同步栅栏 FD 时为右眼复制一份独立 `OwnedFd`；复制失败时返回 `Err(())`，
/// 绝不静默降级为无同步栅栏直接读取右眼图像。
pub(super) fn duplicate_right_eye_sync_fd(
    left_sync_fd: Option<&OwnedFd>,
) -> Result<Option<OwnedFd>, ()> {
    duplicate_right_eye_sync_fd_with(left_sync_fd, dup_owned_fd_cloexec)
}

pub(super) fn duplicate_right_eye_sync_fd_with<T>(
    left_sync_fd: Option<&T>,
    dup_fn: impl FnOnce(&T) -> Option<T>,
) -> Result<Option<T>, ()> {
    match left_sync_fd {
        Some(fd) => dup_fn(fd).map(Some).ok_or(()),
        None => Ok(None),
    }
}

/// 右眼提交失败但左眼已完成 `finish_submitted_frame` 并推进了 DPB 参考状态时，
/// 整对帧不会发往头显，必须强制左眼下一帧输出 IDR 以免无限 GOP 下解码端参考链断裂。
pub(super) fn mark_vr_dropped_after_left_finish<E: VideoEncoderBackend>(left_encoder: &mut E) {
    left_encoder.request_idr();
}

/// 校验双目 `finish_submitted_frame` 结果：若任一侧失败而整对帧被丢弃未发往头显，
/// 对已推进 DPB 状态的编码器（及失败侧以保障同步恢复）显式请求 IDR。
pub(super) fn unwrap_vr_encoded_pair_or_request_idr<T, E, Enc: VideoEncoderBackend>(
    left_pkt_res: Result<T, E>,
    right_pkt_res: Result<T, E>,
    left_encoder: &mut Enc,
    right_encoder: &mut Enc,
) -> Option<(T, T)>
where
    E: std::fmt::Debug,
{
    match (left_pkt_res, right_pkt_res) {
        (Ok(left_pkt), Ok(right_pkt)) => Some((left_pkt, right_pkt)),
        (Err(err), right_res) => {
            tracing::warn!(target: super::LOG_TARGET, ?err, "VR left-eye hardware encode failed");
            if right_res.is_ok() {
                right_encoder.request_idr();
            }
            left_encoder.request_idr();
            None
        }
        (Ok(_), Err(err)) => {
            tracing::warn!(target: super::LOG_TARGET, ?err, "VR right-eye hardware encode failed");
            left_encoder.request_idr();
            right_encoder.request_idr();
            None
        }
    }
}

/// 封装双目视频 Mux 帧：当左右眼均已完成编码推进 DPB 但任一侧封装失败跳过发送时，
/// 必须对左右双目编码器均调用 `request_idr()` 重建参考链。
#[allow(clippy::too_many_arguments)]
pub(super) fn encode_vr_pair_mux_or_request_idr<Enc: VideoEncoderBackend>(
    left_channel: u8,
    left_hdr: &VideoFrameHeader,
    left_annex_b: &[u8],
    right_channel: u8,
    right_hdr: &VideoFrameHeader,
    right_annex_b: &[u8],
    left_encoder: &mut Enc,
    right_encoder: &mut Enc,
) -> Option<(Bytes, Bytes)> {
    let left_mux = match encode_video_mux_frame(left_channel, left_hdr, left_annex_b) {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!(
            target: super::LOG_TARGET,
                        ?err,
                        "VR left-eye mux frame encode failed; dropping stereo pair and requesting IDR on both eyes"
                    );
            left_encoder.request_idr();
            right_encoder.request_idr();
            return None;
        }
    };
    let right_mux = match encode_video_mux_frame(right_channel, right_hdr, right_annex_b) {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!(
            target: super::LOG_TARGET,
                        ?err,
                        "VR right-eye mux frame encode failed; dropping stereo pair and requesting IDR on both eyes"
                    );
            left_encoder.request_idr();
            right_encoder.request_idr();
            return None;
        }
    };
    Some((left_mux, right_mux))
}

/// 封装单路桌面视频 Mux 帧：若已完成硬编推进 DPB 但封装失败跳过发送，立即请求下一帧 IDR。
pub(super) fn encode_desktop_mux_or_request_idr<Enc: VideoEncoderBackend>(
    channel: u8,
    header: &VideoFrameHeader,
    annex_b: &[u8],
    encoder: &mut Enc,
) -> Option<Bytes> {
    match encode_video_mux_frame(channel, header, annex_b) {
        Ok(b) => Some(b),
        Err(err) => {
            tracing::warn!(
            target: super::LOG_TARGET,
                        ?err,
                        "desktop mux frame encode failed; dropping encoded frame and requesting IDR"
                    );
            encoder.request_idr();
            None
        }
    }
}

/// 收到头显 IDR 请求后等待编码器真正产出关键帧的最长丢 P 帧保护窗口，
/// 防止极端驱动未标记 keyframe 时永久卡死发包。
pub(super) const AWAITING_IDR_MAX_DROP_WINDOW: Duration = Duration::from_secs(1);

pub(super) fn should_drop_non_keyframe_while_awaiting_idr(
    awaiting_since: &mut Option<Instant>,
    is_keyframe: bool,
    now: Instant,
) -> bool {
    let Some(since) = *awaiting_since else {
        return false;
    };
    if is_keyframe {
        *awaiting_since = None;
        return false;
    }
    if now.saturating_duration_since(since) >= AWAITING_IDR_MAX_DROP_WINDOW {
        *awaiting_since = None;
        return false;
    }
    true
}

pub(super) fn resolve_eye_texture_desc(
    submitted: &SubmittedOpenXrFrame,
    view: &pico_ipc::render::ProjectionViewDesc,
) -> Option<(PreprocessTextureViewDesc, (u32, u32))> {
    let (_, slot_idx, vk_sc) = submitted
        .vulkan_slots
        .iter()
        .find(|(sc_id, _, _)| *sc_id == view.sub_image.swapchain_id)?;
    let image = vk_sc.slot_image(*slot_idx)?;
    let cached_view = vk_sc.slot_image_view(*slot_idx, view.sub_image.array_index);
    let vk_format = vk::Format::from_raw(vk_sc.format as i32);
    let src_rect = if view.sub_image.width > 0 && view.sub_image.height > 0 {
        PreprocessSourceRect::from_pixels(
            view.sub_image.x,
            view.sub_image.y,
            view.sub_image.width,
            view.sub_image.height,
            vk_sc.width,
            vk_sc.height,
        )
    } else {
        PreprocessSourceRect::FULL
    };
    Some((
        PreprocessTextureViewDesc {
            image,
            cached_view,
            format: vk_format,
            array_layer: view.sub_image.array_index,
            src_rect,
            current_layout: vk::ImageLayout::GENERAL,
        },
        (vk_sc.width, vk_sc.height),
    ))
}

pub(super) fn sanitize_header_foveation_uv(
    uv: [f32; 2],
    render_width: u32,
    render_height: u32,
) -> [f32; 2] {
    let u = if uv[0].is_finite() && (uv[0] != 0.0 || uv[1] != 0.0) {
        uv[0].clamp(0.1875, 0.8125)
    } else {
        0.5
    };
    let v = if uv[1].is_finite() && (uv[0] != 0.0 || uv[1] != 0.0) {
        uv[1].clamp(0.1875, 0.8125)
    } else {
        0.5
    };
    [
        snap_foveation_uv_for_render_dim(u, render_width),
        snap_foveation_uv_for_render_dim(v, render_height),
    ]
}

fn normalize_unit_quat_opt(q: [f32; 4]) -> Option<[f32; 4]> {
    if !q.iter().all(|v| v.is_finite()) {
        return None;
    }
    let norm_sq = f64::from(q[0]).powi(2)
        + f64::from(q[1]).powi(2)
        + f64::from(q[2]).powi(2)
        + f64::from(q[3]).powi(2);
    if norm_sq <= 0.5 || !norm_sq.is_finite() {
        return None;
    }
    let norm = norm_sq.sqrt();
    Some([
        (f64::from(q[0]) / norm) as f32,
        (f64::from(q[1]) / norm) as f32,
        (f64::from(q[2]) / norm) as f32,
        (f64::from(q[3]) / norm) as f32,
    ])
}

pub(crate) fn extract_vr_render_pose(
    left_view: &pico_ipc::render::ProjectionViewDesc,
    right_view: &pico_ipc::render::ProjectionViewDesc,
    pose_snap: &VrRenderPoseSnapshot,
) -> ([f32; 4], [f32; 3]) {
    if let Some(quat) = normalize_unit_quat_opt(left_view.orientation_xyzw) {
        let lp = left_view.position_xyz;
        let rp = right_view.position_xyz;
        let pos = if lp.iter().all(|v| v.is_finite()) && rp.iter().all(|v| v.is_finite()) {
            [
                0.5 * (lp[0] + rp[0]),
                0.5 * (lp[1] + rp[1]),
                0.5 * (lp[2] + rp[2]),
            ]
        } else {
            pose_snap.hmd_pos_xyz
        };
        return (quat, pos);
    }
    (pose_snap.hmd_quat_xyzw, pose_snap.hmd_pos_xyz)
}

pub(super) fn resolve_vr_render_pose_and_timestamps(
    layer_head_pose: Option<&pico_ipc::render::RenderHeadPoseDesc>,
    left_view: &pico_ipc::render::ProjectionViewDesc,
    right_view: &pico_ipc::render::ProjectionViewDesc,
    pose_snap: &VrRenderPoseSnapshot,
    display_time_ns: i64,
) -> ([f32; 4], [f32; 3], u64, i64) {
    if let Some(hp) = layer_head_pose
        && let Some(quat) = normalize_unit_quat_opt(hp.orientation_xyzw)
    {
        let pos = if hp.position_xyz.iter().all(|v| v.is_finite()) {
            hp.position_xyz
        } else {
            pose_snap.hmd_pos_xyz
        };
        let ts_ns = if hp.hmd_timestamp_ns > 0 {
            hp.hmd_timestamp_ns
        } else if pose_snap.valid && pose_snap.hmd_timestamp_ns > 0 {
            pose_snap.hmd_timestamp_ns
        } else {
            display_time_ns.max(0) as u64
        };
        let host_ns = if hp.host_sample_time_ns > 0 {
            hp.host_sample_time_ns
        } else if pose_snap.valid && pose_snap.host_received_at_ns > 0 {
            pose_snap.host_received_at_ns
        } else {
            0
        };
        return (quat, pos, ts_ns, host_ns);
    }

    let (quat, pos) = extract_vr_render_pose(left_view, right_view, pose_snap);
    let ts_ns = if pose_snap.valid && pose_snap.hmd_timestamp_ns > 0 {
        pose_snap.hmd_timestamp_ns
    } else {
        display_time_ns.max(0) as u64
    };
    let host_ns = if pose_snap.valid && pose_snap.host_received_at_ns > 0 {
        pose_snap.host_received_at_ns
    } else {
        0
    };
    (quat, pos, ts_ns, host_ns)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MuxSendOutcome {
    Sent,
    DroppedCongested,
    Disconnected,
}

pub(super) fn send_exit_control_frames_interruptible(
    outbound_tx: &mpsc::Sender<MediaOutboundItem>,
    queue_metrics: Option<&SendQueueMetrics>,
    media_epoch: u64,
    frames: Vec<Bytes>,
    stop_flag: &AtomicBool,
    media_gate: &MediaSessionGate,
    session_gen: u64,
) -> bool {
    let mut item = MediaOutboundItem::ExitControlFrames {
        media_epoch,
        frames,
    };
    let mut waited_ms: u32 = 0;
    for _ in 0..500 {
        if stop_flag.load(Ordering::Acquire)
            || !media_gate.is_frame_authorized(session_gen)
            || queue_metrics.is_some_and(|m| !m.is_media_epoch_current(media_epoch))
        {
            return false;
        }
        match outbound_tx.try_send(item) {
            Ok(()) => {
                if waited_ms > 0
                    && let Some(metrics) = queue_metrics
                {
                    metrics.record_wait_ms(waited_ms);
                }
                return true;
            }
            Err(mpsc::error::TrySendError::Full(returned)) => {
                item = returned;
                thread::sleep(Duration::from_millis(2));
                waited_ms = waited_ms.saturating_add(2);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return false,
        }
    }
    false
}

pub(super) fn send_media_item_interruptible(
    outbound_tx: &mpsc::Sender<MediaOutboundItem>,
    queue_metrics: Option<&SendQueueMetrics>,
    mut item: MediaOutboundItem,
    stop_flag: &AtomicBool,
    media_gate: &MediaSessionGate,
    session_gen: u64,
) -> MuxSendOutcome {
    let media_epoch = item.media_epoch();
    let mut waited_ms: u32 = 0;
    for _ in 0..25 {
        if stop_flag.load(Ordering::Acquire)
            || !media_gate.is_frame_authorized(session_gen)
            || queue_metrics.is_some_and(|m| !m.is_media_epoch_current(media_epoch))
        {
            return MuxSendOutcome::Disconnected;
        }
        match outbound_tx.try_send(item) {
            Ok(()) => {
                if waited_ms > 0
                    && let Some(metrics) = queue_metrics
                {
                    metrics.record_wait_ms(waited_ms);
                }
                return MuxSendOutcome::Sent;
            }
            Err(mpsc::error::TrySendError::Full(returned)) => {
                item = returned;
                thread::sleep(Duration::from_millis(2));
                waited_ms = waited_ms.saturating_add(2);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return MuxSendOutcome::Disconnected,
        }
    }
    // 发送缓冲持续拥塞时原子丢弃该媒体项（单帧或双目成对帧）而不阻塞或死锁线程，上报背压信号给 ABR 控制器并由调用方触发下一帧 IDR 保参考链完整
    if let Some(metrics) = queue_metrics {
        metrics.record_wait_ms(waited_ms);
        metrics.record_drop();
    }
    MuxSendOutcome::DroppedCongested
}

pub(super) struct RateWindow {
    samples: VecDeque<(Instant, usize)>,
}

impl RateWindow {
    const WINDOW: Duration = Duration::from_secs(1);

    pub(super) fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(128),
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some(&(front_ts, _)) = self.samples.front() {
            if now.saturating_duration_since(front_ts) > Self::WINDOW {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    pub(super) fn record(&mut self, now: Instant, bytes: usize) {
        self.samples.push_back((now, bytes));
        self.prune(now);
    }

    pub(super) fn snapshot(&mut self, now: Instant) -> (f32, u32) {
        self.prune(now);
        let Some(&(first, _)) = self.samples.front() else {
            return (0.0, 0);
        };
        let Some(&(last, _)) = self.samples.back() else {
            return (0.0, 0);
        };
        if now.saturating_duration_since(last) > Self::WINDOW {
            self.samples.clear();
            return (0.0, 0);
        }
        let total_bytes: usize = self.samples.iter().map(|(_, b)| *b).sum();
        if self.samples.len() == 1 {
            return (1.0, ((total_bytes as u64) * 8 / 1_000) as u32);
        }
        let sample_span = last.saturating_duration_since(first).as_secs_f64();
        let elapsed_since_first = now.saturating_duration_since(first).as_secs_f64();
        let span_s = elapsed_since_first.max(sample_span).max(0.05);
        let fps = ((self.samples.len() - 1) as f64 / span_s).clamp(0.0, 240.0) as f32;
        let kbps = (((total_bytes as f64) * 8.0) / span_s / 1_000.0).clamp(0.0, f64::from(u32::MAX))
            as u32;
        (fps, kbps)
    }
}
