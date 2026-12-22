use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ash::vk;
use pico_ipc::time::MonotonicNs;
use pico_protocol::media::{VideoFrameHeader, encode_video_mux_frame};
use tokio::sync::{mpsc, watch};

use super::helpers::{MuxSendOutcome, send_media_item_interruptible};
use super::vr_worker::VrStereoWorkerParams;
use crate::media_gate::MediaSessionGate;
use crate::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessSourceRect, PreprocessTextureViewDesc,
    PreprocessWarpConfig, UploadedCpuImage,
};
use crate::protocol_session::{MediaOutboundItem, SendQueueMetrics};
use crate::tracking_ingest::VrRenderPoseSnapshot;
use crate::video_encoder::{VideoEncoderBackend, VulkanVideoBackend};

#[allow(clippy::too_many_arguments)]
pub(super) fn maybe_emit_vr_idle_placeholder(
    params: &VrStereoWorkerParams,
    visible_extent: Option<(u32, u32)>,
    worker_started_at: Instant,
    total_pushed: u64,
    stop_bg: &AtomicBool,
    left_idr_bg: &AtomicBool,
    right_idr_bg: &AtomicBool,
    media_gate: &MediaSessionGate,
    outbound_tx: &mpsc::Sender<MediaOutboundItem>,
    queue_metrics: Option<&SendQueueMetrics>,
    vr_pose_rx: &watch::Receiver<VrRenderPoseSnapshot>,
    left_encoder: &mut VulkanVideoBackend,
    right_encoder: &mut VulkanVideoBackend,
    left_preprocess: &mut FramePreprocessPass,
    right_preprocess: &mut FramePreprocessPass,
    idle_black_tex: &mut Option<UploadedCpuImage>,
    last_valid_pose_snap: &mut VrRenderPoseSnapshot,
    frame_index: &mut u32,
    idle_placeholder_pushed: &mut bool,
    last_idle_placeholder_at: &mut Option<Instant>,
) {
    // OpenXR 应用加载期间（尚未递交任何真实渲染帧）：
    // 在 350ms 空载或收到头显按需 IDR 请求时推送纯黑双目占位 IDR 帧，
    // 确保头显 MediaCodec 立即完成首帧解码初始化而不是一直黑死在 0 帧等待；
    // 并在推送后重武装双目 IDR，保证第一帧真实游戏画面到达时立即以 IDR 切入。
    let pending_idle_idr =
        left_idr_bg.load(Ordering::Acquire) || right_idr_bg.load(Ordering::Acquire);
    let should_emit_idle_placeholder = total_pushed == 0
        && !stop_bg.load(Ordering::Acquire)
        && media_gate.is_frame_authorized(params.session_gen)
        && ((!*idle_placeholder_pushed
            && worker_started_at.elapsed() >= Duration::from_millis(350))
            || (pending_idle_idr
                && (*last_idle_placeholder_at)
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(250))));
    if should_emit_idle_placeholder {
        left_idr_bg.store(false, Ordering::Release);
        right_idr_bg.store(false, Ordering::Release);
        if idle_black_tex.is_none() {
            let black_rgba = [0u8, 0, 0, 255].repeat(64 * 64);
            *idle_black_tex = left_preprocess
                .upload_cpu_pixels(&black_rgba, 64, 64, 64 * 4, vk::Format::R8G8B8A8_UNORM)
                .ok();
        }
        if let Some(ref black) = *idle_black_tex {
            left_encoder.request_idr();
            right_encoder.request_idr();
            let black_input = PreprocessInputSource::Single {
                source: PreprocessTextureViewDesc {
                    image: black.image,
                    cached_view: Some(black.view),
                    format: vk::Format::R8G8B8A8_UNORM,
                    array_layer: 0,
                    src_rect: PreprocessSourceRect::FULL,
                    current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                },
                swap_rb: false,
                flip_y: false,
            };
            let l_target = left_encoder.prepare_input_target();
            let r_target = right_encoder.prepare_input_target();
            let now_ns = MonotonicNs::now().as_ns();
            if let Ok(mut lp) = left_preprocess.submit_frame_with_warp_async(
                &black_input,
                visible_extent,
                PreprocessWarpConfig::Linear,
                None,
                Some(l_target),
            ) && let Ok(ltok) = left_encoder.submit_prepared_frame(now_ns)
            {
                if let Ok(mut rp) = right_preprocess.submit_frame_with_warp_async(
                    &black_input,
                    visible_extent,
                    PreprocessWarpConfig::Linear,
                    None,
                    Some(r_target),
                ) && let Ok(rtok) = right_encoder.submit_prepared_frame(now_ns)
                {
                    let l_res = left_encoder.finish_submitted_frame(ltok);
                    if l_res.is_ok() {
                        lp.mark_gpu_completed();
                    }
                    drop(lp);
                    let r_res = right_encoder.finish_submitted_frame(rtok);
                    if r_res.is_ok() {
                        rp.mark_gpu_completed();
                    }
                    drop(rp);
                    if let (Ok(lpkt), Ok(rpkt)) = (l_res, r_res) {
                        let latest_pose = *vr_pose_rx.borrow();
                        if latest_pose.valid {
                            *last_valid_pose_snap = latest_pose;
                        }
                        let p = if latest_pose.valid {
                            latest_pose
                        } else {
                            *last_valid_pose_snap
                        };
                        let q = if p.valid {
                            p.hmd_quat_xyzw
                        } else {
                            [0.0, 0.0, 0.0, 1.0]
                        };
                        let pos = if p.valid {
                            p.hmd_pos_xyz
                        } else {
                            [0.0, 0.0, 0.0]
                        };
                        let l_hdr = VideoFrameHeader::vr_from_hmd_pose(
                            *frame_index,
                            q,
                            pos,
                            [0.5, 0.5],
                            p.hmd_timestamp_ns,
                            0,
                            0,
                            0,
                        );
                        let r_hdr = VideoFrameHeader::vr_from_hmd_pose(
                            *frame_index,
                            q,
                            pos,
                            [0.5, 0.5],
                            p.hmd_timestamp_ns,
                            0,
                            0,
                            0,
                        );
                        if let (Ok(lmux), Ok(rmux)) = (
                            encode_video_mux_frame(
                                params.left_hmd_channel,
                                &l_hdr,
                                &lpkt.annex_b_data,
                            ),
                            encode_video_mux_frame(
                                params.right_hmd_channel,
                                &r_hdr,
                                &rpkt.annex_b_data,
                            ),
                        ) && matches!(
                            send_media_item_interruptible(
                                outbound_tx,
                                queue_metrics,
                                MediaOutboundItem::StereoPair {
                                    media_epoch: params.media_epoch,
                                    left_channel: params.left_hmd_channel,
                                    right_channel: params.right_hmd_channel,
                                    is_keyframe: lpkt.is_keyframe && rpkt.is_keyframe,
                                    left: lmux,
                                    right: rmux,
                                },
                                stop_bg,
                                media_gate,
                                params.session_gen,
                            ),
                            MuxSendOutcome::Sent
                        ) {
                            *frame_index = frame_index.wrapping_add(1);
                            *idle_placeholder_pushed = true;
                            *last_idle_placeholder_at = Some(Instant::now());
                        }
                    }
                } else {
                    if left_encoder.finish_submitted_frame(ltok).is_ok() {
                        lp.mark_gpu_completed();
                    }
                    drop(lp);
                }
            }
            left_encoder.request_idr();
            right_encoder.request_idr();
        }
    }
}
