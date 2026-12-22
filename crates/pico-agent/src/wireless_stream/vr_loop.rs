use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use ash::vk;
use bytes::Bytes;
use pico_ipc::control::ActiveStreamingMode;
use pico_ipc::time::MonotonicNs;
use pico_protocol::media::VideoFrameHeader;
use tokio::sync::{mpsc, watch};

use super::config::{
    CompletedOpenXrConsume, VrEncodeScalingMode, WirelessStreamTelemetryUpdate,
    codec_profile_display_name,
};
use super::helpers::{
    MuxSendOutcome, RateWindow, duplicate_right_eye_sync_fd, encode_vr_pair_mux_or_request_idr,
    mark_vr_dropped_after_left_finish, resolve_eye_texture_desc,
    resolve_vr_render_pose_and_timestamps, sanitize_header_foveation_uv,
    send_exit_control_frames_interruptible, send_media_item_interruptible,
    should_drop_non_keyframe_while_awaiting_idr, unwrap_vr_encoded_pair_or_request_idr,
};
use super::vr_idle::maybe_emit_vr_idle_placeholder;
use super::vr_worker::{VrFrameQueue, VrStereoWorkerParams, emit_completed_openxr_consume};
use crate::media_gate::MediaSessionGate;
use crate::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessWarpConfig, UploadedCpuImage,
};
use crate::protocol_session::{MediaOutboundItem, SendQueueMetrics};
use crate::tracking_ingest::VrRenderPoseSnapshot;
use crate::video_encoder::{VideoEncoderBackend, VulkanVideoBackend};

pub(super) struct VrStereoLoopContext {
    pub(super) params: VrStereoWorkerParams,
    pub(super) visible_extent: Option<(u32, u32)>,
    pub(super) coded_w: u32,
    pub(super) coded_h: u32,
    pub(super) initial_total_kbps: u32,
    pub(super) left_encoder: VulkanVideoBackend,
    pub(super) right_encoder: VulkanVideoBackend,
    pub(super) left_preprocess: FramePreprocessPass,
    pub(super) right_preprocess: FramePreprocessPass,
    pub(super) frame_queue_bg: Arc<VrFrameQueue>,
    pub(super) exit_frames_rx: std_mpsc::Receiver<Vec<Bytes>>,
    pub(super) stop_bg: Arc<AtomicBool>,
    pub(super) left_idr_bg: Arc<AtomicBool>,
    pub(super) right_idr_bg: Arc<AtomicBool>,
    pub(super) target_total_bg: Arc<AtomicU32>,
    pub(super) media_gate: Arc<MediaSessionGate>,
    pub(super) outbound_tx: mpsc::Sender<MediaOutboundItem>,
    pub(super) queue_metrics: Option<Arc<SendQueueMetrics>>,
    pub(super) vr_pose_rx: watch::Receiver<VrRenderPoseSnapshot>,
    pub(super) complete_tx: mpsc::Sender<CompletedOpenXrConsume>,
    pub(super) telemetry_tx: mpsc::Sender<WirelessStreamTelemetryUpdate>,
}

pub(super) fn run_vr_stereo_worker_loop(ctx: VrStereoLoopContext) {
    let VrStereoLoopContext {
        params,
        visible_extent,
        coded_w,
        coded_h,
        initial_total_kbps,
        mut left_encoder,
        mut right_encoder,
        mut left_preprocess,
        mut right_preprocess,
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
    } = ctx;
    let worker_started_at = Instant::now();
    let mut idle_placeholder_pushed = false;
    let mut last_idle_placeholder_at: Option<Instant> = None;
    let mut idle_black_tex: Option<UploadedCpuImage> = None;
    let mut current_total_kbps = initial_total_kbps;
    let mut frame_index: u32 = 0;
    let mut total_pushed: u64 = 0;
    let mut last_valid_pose_snap = *vr_pose_rx.borrow();
    let mut rate_window = RateWindow::new();
    let mut last_telemetry_emit = Instant::now() - Duration::from_secs(1);
    let mut last_emitted_fps: f32 = 0.0;
    let mut last_emitted_kbps: u32 = 0;
    let mut left_awaiting_idr_since: Option<Instant> = None;
    let mut right_awaiting_idr_since: Option<Instant> = None;

    while !stop_bg.load(Ordering::Acquire) {
        if !media_gate.is_frame_authorized(params.session_gen) {
            break;
        }

        // 在线动态码率更新：每帧开始前检查目标总码率并平滑均分至左右眼编码器（不重建会话、不闪烁）。
        let desired_total_kbps = target_total_bg.load(Ordering::Acquire).max(1_000);
        if desired_total_kbps != current_total_kbps {
            let per_eye_kbps = (desired_total_kbps / 2).max(500);
            let per_eye_bps = u64::from(per_eye_kbps) * 1_000;
            let left_res = left_encoder.update_bitrate(per_eye_bps);
            let right_res = right_encoder.update_bitrate(per_eye_bps);
            if let Err(err) = left_res {
                tracing::warn!(
                target: super::LOG_TARGET,
                                            ?err,
                                            per_eye_kbps,
                                            "VR left-eye online ABR bitrate update failed"
                                        );
            }
            if let Err(err) = right_res {
                tracing::warn!(
                target: super::LOG_TARGET,
                                            ?err,
                                            per_eye_kbps,
                                            "VR right-eye online ABR bitrate update failed"
                                        );
            }
            current_total_kbps = desired_total_kbps;
            tracing::debug!(
            target: super::LOG_TARGET,
                                    total_kbps = current_total_kbps,
                                    per_eye_kbps,
                                    "applied online ABR bitrate update to VR stereo encoders"
                                );
        }

        let mut submitted = match frame_queue_bg.recv_timeout(Duration::from_millis(25)) {
            Ok(f) => f,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                maybe_emit_vr_idle_placeholder(
                    &params,
                    visible_extent,
                    worker_started_at,
                    total_pushed,
                    &stop_bg,
                    &left_idr_bg,
                    &right_idr_bg,
                    &media_gate,
                    &outbound_tx,
                    queue_metrics.as_deref(),
                    &vr_pose_rx,
                    &mut left_encoder,
                    &mut right_encoder,
                    &mut left_preprocess,
                    &mut right_preprocess,
                    &mut idle_black_tex,
                    &mut last_valid_pose_snap,
                    &mut frame_index,
                    &mut idle_placeholder_pushed,
                    &mut last_idle_placeholder_at,
                );
                if total_pushed > 0
                    && !stop_bg.load(Ordering::Acquire)
                    && last_telemetry_emit.elapsed() >= Duration::from_millis(250)
                {
                    let now = Instant::now();
                    let (push_fps, push_bitrate_kbps) = rate_window.snapshot(now);
                    if (push_fps - last_emitted_fps).abs() >= 0.05
                        || push_bitrate_kbps != last_emitted_kbps
                    {
                        last_telemetry_emit = now;
                        last_emitted_fps = push_fps;
                        last_emitted_kbps = push_bitrate_kbps;
                        let _ = telemetry_tx.try_send(WirelessStreamTelemetryUpdate {
                            mode: ActiveStreamingMode::VrStereo,
                            display_id: None,
                            encoder_backend: "Vulkan Video".to_owned(),
                            codec_name: codec_profile_display_name(params.resolved_codec)
                                .to_owned(),
                            visible_width: params.encode_config.src_eye_width,
                            visible_height: params.encode_config.src_eye_height,
                            coded_width: coded_w,
                            coded_height: coded_h,
                            active_video_tracks: 2,
                            push_fps,
                            push_bitrate_kbps,
                            target_bitrate_kbps: current_total_kbps,
                            pushed_frame_count: total_pushed,
                        });
                    }
                }
                continue;
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
        };

        if stop_bg.load(Ordering::Acquire) || !media_gate.is_frame_authorized(params.session_gen) {
            emit_completed_openxr_consume(
                &complete_tx,
                submitted.session_id,
                submitted.in_flight_slots,
            );
            break;
        }

        let render_start = Instant::now();
        let Some(layer) = submitted.layers.first() else {
            emit_completed_openxr_consume(
                &complete_tx,
                submitted.session_id,
                submitted.in_flight_slots,
            );
            continue;
        };
        if layer.views.len() < 2 {
            emit_completed_openxr_consume(
                &complete_tx,
                submitted.session_id,
                submitted.in_flight_slots,
            );
            continue;
        }

        let left_view = &layer.views[0];
        let right_view = &layer.views[1];
        let left_desc = resolve_eye_texture_desc(&submitted, left_view);
        let right_desc = resolve_eye_texture_desc(&submitted, right_view);

        let (Some((left_tex, left_tex_extent)), Some((mut right_tex, right_tex_extent))) =
            (left_desc, right_desc)
        else {
            tracing::debug!(
            target: super::LOG_TARGET,
                                    session_id = submitted.session_id,
                                    "OpenXR submitted frame carries no real Vulkan swapchain image; skipping encode and releasing slot"
                                );
            emit_completed_openxr_consume(
                &complete_tx,
                submitted.session_id,
                submitted.in_flight_slots,
            );
            continue;
        };

        // 左右眼若共享同一张 Swapchain 图像的同一 array_layer（如单图 SBS），
        // 左眼预处理先将其切到 SHADER_READ_ONLY_OPTIMAL，右眼沿用该布局避免重复无效转换。
        if right_tex.image == left_tex.image && right_tex.array_layer == left_tex.array_layer {
            right_tex.current_layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        }

        let left_input = PreprocessInputSource::Single {
            source: left_tex,
            swap_rb: false,
            flip_y: false,
        };
        let right_input = PreprocessInputSource::Single {
            source: right_tex,
            swap_rb: false,
            flip_y: false,
        };

        if left_idr_bg.swap(false, Ordering::AcqRel) {
            left_encoder.request_idr();
            left_awaiting_idr_since = Some(Instant::now());
        }
        if right_idr_bg.swap(false, Ordering::AcqRel) {
            right_encoder.request_idr();
            right_awaiting_idr_since = Some(Instant::now());
        }

        let left_sync_fd = submitted.sync_fd.take();
        let right_sync_fd = match duplicate_right_eye_sync_fd(left_sync_fd.as_ref()) {
            Ok(fd) => fd,
            Err(()) => {
                tracing::warn!(
                target: super::LOG_TARGET,
                                            session_id = submitted.session_id,
                                            "failed to duplicate OpenXR acquire sync_fd for right eye; skipping stereo frame and releasing slot"
                                        );
                emit_completed_openxr_consume(
                    &complete_tx,
                    submitted.session_id,
                    submitted.in_flight_slots,
                );
                continue;
            }
        };

        let left_target = left_encoder.prepare_input_target();
        let right_target = right_encoder.prepare_input_target();
        let display_time_ns = submitted.display_time.as_ns();

        // 在送入 GPU 预处理与编码前冻结本帧注视点坐标及渲染位姿/时间戳配对：
        // 保证正向 ET-AADT 着色器使用的注视中心与发往头显 60B 包头 [32..40] 严格同帧一致，
        // 且 [4..32] 渲染位姿与 [40..48] hmd_timestamp_ns 不被 10ms 编码耗时后的新网络包覆盖。
        let latest_pose = *vr_pose_rx.borrow();
        if latest_pose.valid {
            last_valid_pose_snap = latest_pose;
        }
        let pose_snap = if latest_pose.valid {
            latest_pose
        } else {
            last_valid_pose_snap
        };
        // 在送入 GPU 预处理与编码前执行唯一一次按单眼渲染分辨率的 ET-AADT 色度网格对齐并冻结本帧配对：
        // 保证正向 ET-AADT 着色器使用的注视中心与发往头显 60B 包头 [32..40] 严格同帧一致。
        let frozen_left_uv = sanitize_header_foveation_uv(
            pose_snap.left_foveation_uv,
            params.encode_config.src_eye_width,
            params.encode_config.src_eye_height,
        );
        let frozen_right_uv = sanitize_header_foveation_uv(
            pose_snap.right_foveation_uv,
            params.encode_config.src_eye_width,
            params.encode_config.src_eye_height,
        );
        let (left_warp, right_warp) = match params.encode_config.scaling_mode {
            VrEncodeScalingMode::EtAadt => {
                let large_size =
                    VrEncodeScalingMode::is_et_aadt_large_tier(params.encode_config.src_eye_width);
                (
                    PreprocessWarpConfig::EtAadt {
                        center_uv: frozen_left_uv,
                        large_size,
                        src_extent: Some(left_tex_extent),
                    },
                    PreprocessWarpConfig::EtAadt {
                        center_uv: frozen_right_uv,
                        large_size,
                        src_extent: Some(right_tex_extent),
                    },
                )
            }
            VrEncodeScalingMode::LinearDirect | VrEncodeScalingMode::ScaledHalfLinear => {
                (PreprocessWarpConfig::Linear, PreprocessWarpConfig::Linear)
            }
        };
        let (render_quat, render_pos, hmd_pose_ts_ns, pose_origin_host_ns) =
            resolve_vr_render_pose_and_timestamps(
                layer.render_head_pose.as_ref(),
                left_view,
                right_view,
                &pose_snap,
                display_time_ns,
            );

        // 双目流水提交：左眼预处理 -> 左眼编码提交 -> 右眼预处理 -> 右眼编码提交（零中间 CPU Fence 串行等待）
        let mut left_pending = match left_preprocess.submit_frame_with_warp_async(
            &left_input,
            visible_extent,
            left_warp,
            left_sync_fd,
            Some(left_target),
        ) {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(target: super::LOG_TARGET, ?err, "VR left-eye GPU preprocess submit failed");
                emit_completed_openxr_consume(
                    &complete_tx,
                    submitted.session_id,
                    submitted.in_flight_slots,
                );
                continue;
            }
        };

        let left_enc_start = Instant::now();
        let left_in_flight = match left_encoder.submit_prepared_frame(display_time_ns) {
            Ok(token) => token,
            Err(err) => {
                tracing::warn!(target: super::LOG_TARGET, ?err, "VR left-eye hardware encode submit failed");
                drop(left_pending);
                emit_completed_openxr_consume(
                    &complete_tx,
                    submitted.session_id,
                    submitted.in_flight_slots,
                );
                continue;
            }
        };

        let mut right_pending = match right_preprocess.submit_frame_with_warp_async(
            &right_input,
            visible_extent,
            right_warp,
            right_sync_fd,
            Some(right_target),
        ) {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(target: super::LOG_TARGET, ?err, "VR right-eye GPU preprocess submit failed");
                // 回收已在途的左眼编码任务后再归还槽位，保证 Vulkan 命令缓冲与 Fence 状态完整；
                // 该对帧被丢弃未发往头显，必须请求左眼下一帧输出 IDR 以防无限 GOP 参考链断裂。
                if left_encoder.finish_submitted_frame(left_in_flight).is_ok() {
                    left_pending.mark_gpu_completed();
                }
                mark_vr_dropped_after_left_finish(&mut left_encoder);
                drop(left_pending);
                emit_completed_openxr_consume(
                    &complete_tx,
                    submitted.session_id,
                    submitted.in_flight_slots,
                );
                continue;
            }
        };

        let right_enc_start = Instant::now();
        let right_in_flight = match right_encoder.submit_prepared_frame(display_time_ns) {
            Ok(token) => token,
            Err(err) => {
                tracing::warn!(target: super::LOG_TARGET, ?err, "VR right-eye hardware encode submit failed");
                if left_encoder.finish_submitted_frame(left_in_flight).is_ok() {
                    left_pending.mark_gpu_completed();
                }
                mark_vr_dropped_after_left_finish(&mut left_encoder);
                drop(left_pending);
                drop(right_pending);
                emit_completed_openxr_consume(
                    &complete_tx,
                    submitted.session_id,
                    submitted.in_flight_slots,
                );
                continue;
            }
        };

        let render_duration_ms = if frame_index == 0 {
            0
        } else {
            render_start.elapsed().as_millis().min(u128::from(u32::MAX)) as u32
        };

        // 依次等待回收左眼与右眼码流、立即归还 OpenXR Swapchain 槽位，
        // 确认双目均编码与封装成功后再成对发出左右眼通道包
        let left_pkt_res = left_encoder.finish_submitted_frame(left_in_flight);
        if left_pkt_res.is_ok() {
            left_pending.mark_gpu_completed();
        }
        drop(left_pending);
        let left_enc_ms = left_enc_start
            .elapsed()
            .as_millis()
            .min(u128::from(u32::MAX)) as u32;

        let right_pkt_res = right_encoder.finish_submitted_frame(right_in_flight);
        if right_pkt_res.is_ok() {
            right_pending.mark_gpu_completed();
        }
        drop(right_pending);
        let right_enc_ms = right_enc_start
            .elapsed()
            .as_millis()
            .min(u128::from(u32::MAX)) as u32;

        let pose_age_ms = if pose_origin_host_ns > 0 {
            (MonotonicNs::now()
                .as_ns()
                .saturating_sub(pose_origin_host_ns)
                .max(0)
                / 1_000_000)
                .min(i64::from(u32::MAX)) as u32
        } else {
            0
        };

        // 双目 GPU 预处理与编码均已读完 Swapchain 图像，立即归还 OpenXR Swapchain 槽位至 Free/AcquiredByApp
        emit_completed_openxr_consume(
            &complete_tx,
            submitted.session_id,
            submitted.in_flight_slots.clone(),
        );
        drop(submitted);

        let Some((left_pkt, right_pkt)) = unwrap_vr_encoded_pair_or_request_idr(
            left_pkt_res,
            right_pkt_res,
            &mut left_encoder,
            &mut right_encoder,
        ) else {
            let now_drop = Instant::now();
            left_awaiting_idr_since = Some(now_drop);
            right_awaiting_idr_since = Some(now_drop);
            continue;
        };

        if left_idr_bg.swap(false, Ordering::AcqRel) {
            left_encoder.request_idr();
            left_awaiting_idr_since = Some(Instant::now());
            if let Some(m) = queue_metrics.as_deref() {
                m.mark_channel_awaiting_idr(params.left_hmd_channel);
                m.mark_channel_awaiting_idr(params.right_hmd_channel);
            }
        }
        if right_idr_bg.swap(false, Ordering::AcqRel) {
            right_encoder.request_idr();
            right_awaiting_idr_since = Some(Instant::now());
            if let Some(m) = queue_metrics.as_deref() {
                m.mark_channel_awaiting_idr(params.left_hmd_channel);
                m.mark_channel_awaiting_idr(params.right_hmd_channel);
            }
        }
        let was_awaiting_pair_idr =
            left_awaiting_idr_since.is_some() || right_awaiting_idr_since.is_some();
        let now_idr_check = Instant::now();
        let drop_left = should_drop_non_keyframe_while_awaiting_idr(
            &mut left_awaiting_idr_since,
            left_pkt.is_keyframe,
            now_idr_check,
        );
        let drop_right = should_drop_non_keyframe_while_awaiting_idr(
            &mut right_awaiting_idr_since,
            right_pkt.is_keyframe,
            now_idr_check,
        );
        if drop_left || drop_right {
            // 等待 IDR 产出前丢弃已编出的旧 P 帧，双目同步请求 IDR 保持无限 GOP 参考链一致
            left_encoder.request_idr();
            right_encoder.request_idr();
            if left_awaiting_idr_since.is_none() {
                left_awaiting_idr_since = Some(now_idr_check);
            }
            if right_awaiting_idr_since.is_none() {
                right_awaiting_idr_since = Some(now_idr_check);
            }
            if let Some(m) = queue_metrics.as_deref() {
                m.mark_channel_awaiting_idr(params.left_hmd_channel);
                m.mark_channel_awaiting_idr(params.right_hmd_channel);
            }
            continue;
        }
        let pair_is_keyframe = left_pkt.is_keyframe && right_pkt.is_keyframe;
        if was_awaiting_pair_idr
            && left_awaiting_idr_since.is_none()
            && right_awaiting_idr_since.is_none()
            && !pair_is_keyframe
            && let Some(m) = queue_metrics.as_deref()
        {
            m.clear_channel_awaiting_idr(params.left_hmd_channel);
            m.clear_channel_awaiting_idr(params.right_hmd_channel);
        }

        let left_hdr = VideoFrameHeader::vr_from_hmd_pose(
            frame_index,
            render_quat,
            render_pos,
            frozen_left_uv,
            hmd_pose_ts_ns,
            pose_age_ms,
            left_enc_ms,
            render_duration_ms,
        );
        let right_hdr = VideoFrameHeader::vr_from_hmd_pose(
            frame_index,
            render_quat,
            render_pos,
            frozen_right_uv,
            hmd_pose_ts_ns,
            pose_age_ms,
            right_enc_ms,
            render_duration_ms,
        );

        let Some((left_mux, right_mux)) = encode_vr_pair_mux_or_request_idr(
            params.left_hmd_channel,
            &left_hdr,
            &left_pkt.annex_b_data,
            params.right_hmd_channel,
            &right_hdr,
            &right_pkt.annex_b_data,
            &mut left_encoder,
            &mut right_encoder,
        ) else {
            continue;
        };
        let pair_bytes = left_mux.len() + right_mux.len();

        match send_media_item_interruptible(
            &outbound_tx,
            queue_metrics.as_deref(),
            MediaOutboundItem::StereoPair {
                media_epoch: params.media_epoch,
                left_channel: params.left_hmd_channel,
                right_channel: params.right_hmd_channel,
                is_keyframe: pair_is_keyframe,
                left: left_mux,
                right: right_mux,
            },
            &stop_bg,
            &media_gate,
            params.session_gen,
        ) {
            MuxSendOutcome::Sent => {}
            MuxSendOutcome::DroppedCongested => {
                tracing::warn!(
                target: super::LOG_TARGET,
                                            frame_index,
                                            "VR stereo media channel congested; atomically dropping left+right pair and requesting IDR on both eyes"
                                        );
                left_encoder.request_idr();
                right_encoder.request_idr();
                let now_drop = Instant::now();
                left_awaiting_idr_since = Some(now_drop);
                right_awaiting_idr_since = Some(now_drop);
                if let Some(m) = queue_metrics.as_deref() {
                    m.mark_channel_awaiting_idr(params.left_hmd_channel);
                    m.mark_channel_awaiting_idr(params.right_hmd_channel);
                }
                continue;
            }
            MuxSendOutcome::Disconnected => break,
        }

        frame_index = frame_index.wrapping_add(1);
        total_pushed = total_pushed.saturating_add(1);
        let now = Instant::now();
        rate_window.record(now, pair_bytes);

        if !stop_bg.load(Ordering::Acquire)
            && (total_pushed == 1 || last_telemetry_emit.elapsed() >= Duration::from_millis(250))
        {
            last_telemetry_emit = now;
            let (push_fps, push_bitrate_kbps) = rate_window.snapshot(now);
            last_emitted_fps = push_fps;
            last_emitted_kbps = push_bitrate_kbps;
            let _ = telemetry_tx.try_send(WirelessStreamTelemetryUpdate {
                mode: ActiveStreamingMode::VrStereo,
                display_id: None,
                encoder_backend: "Vulkan Video".to_owned(),
                codec_name: codec_profile_display_name(params.resolved_codec).to_owned(),
                visible_width: params.encode_config.src_eye_width,
                visible_height: params.encode_config.src_eye_height,
                coded_width: coded_w,
                coded_height: coded_h,
                active_video_tracks: 2,
                push_fps,
                push_bitrate_kbps,
                target_bitrate_kbps: current_total_kbps,
                pushed_frame_count: total_pushed,
            });
        }
    }

    // 无论因停流、取消排空、授权世代变更还是底层连接断开退出主循环，
    // 原子关闭接收端并排空队列中尚未取出的全部残留帧，确保所有在途 Swapchain 槽位 100% 归还。
    for rem in frame_queue_bg.close_receiver_and_drain() {
        emit_completed_openxr_consume(&complete_tx, rem.session_id, rem.in_flight_slots);
    }

    // 若经 `finish_draining_nonblocking` 优雅排空完队列尾帧退出，且未被取消或撤销会话世代，
    // 按序在同一 `outbound_tx` 媒体队列末尾发出拆轨过渡帧与状态回退帧，保证所有 VR 视频帧严格先于拆轨帧到达头显。
    if !stop_bg.load(Ordering::Acquire)
        && media_gate.is_frame_authorized(params.session_gen)
        && let Ok(exit_frames) = exit_frames_rx.try_recv()
        && !exit_frames.is_empty()
    {
        let _ = send_exit_control_frames_interruptible(
            &outbound_tx,
            queue_metrics.as_deref(),
            params.media_epoch,
            exit_frames,
            &stop_bg,
            &media_gate,
            params.session_gen,
        );
    }
}
