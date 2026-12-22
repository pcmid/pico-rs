use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ash::vk;
use pico_ipc::control::ActiveStreamingMode;
use pico_ipc::time::MonotonicNs;
use pico_protocol::media::{VideoFrameHeader, align_hevc_dim_64};
use tokio::sync::mpsc;

use super::config::{
    DesktopFrameProvider, DesktopFrameProviderFactory, DesktopWorkerCaptureSource,
    RealDesktopCaptureProvider, WirelessStreamTelemetryUpdate, codec_profile_display_name,
};
use super::helpers::{
    MuxSendOutcome, RateWindow, encode_desktop_mux_or_request_idr, send_media_item_interruptible,
    should_drop_non_keyframe_while_awaiting_idr,
};
use crate::desktop_capture::{CapturedFrameBacking, DesktopCaptureConfig, DesktopCaptureSource};
use crate::gpu_vulkan::VulkanGpuContext;
use crate::media_gate::MediaSessionGate;
use crate::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessSourceRect, PreprocessTextureViewDesc,
    VideoColorRange,
};
use crate::protocol_session::{MediaOutboundItem, SendQueueMetrics};
use crate::video_encoder::{
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VulkanVideoBackend,
};

#[derive(Clone, Debug)]
pub struct DesktopStreamWorkerParams {
    pub session_gen: u64,
    pub media_epoch: u64,
    pub display_id: String,
    pub is_virtual_display: bool,
    pub hmd_video_channel: u8,
    pub visible_width: u32,
    pub visible_height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: VideoCodecProfile,
    pub active_video_tracks: u32,
    pub capture_config: DesktopCaptureConfig,
}

enum DesktopWorkerCommand {
    Reconfigure {
        visible_width: u32,
        visible_height: u32,
        fps: u32,
        bitrate_kbps: u32,
    },
    /// ABR 在线动态调整码率（不重建会话、不重置帧号、不强制 IDR，平滑生效）。
    UpdateBitrate(u32),
    UpdateOutboundChannel(u8),
    UpdateActiveVideoTracks(u32),
    SetPaintCursors(bool),
}

pub struct DesktopWirelessWorker {
    cmd_tx: std_mpsc::Sender<DesktopWorkerCommand>,
    stop_flag: Arc<AtomicBool>,
    idr_flag: Arc<AtomicBool>,
    applied_bitrate_kbps: Arc<AtomicU32>,
    thread: Option<JoinHandle<()>>,
}

impl DesktopWirelessWorker {
    pub fn start(
        gpu_ctx: Arc<VulkanGpuContext>,
        params: DesktopStreamWorkerParams,
        media_gate: Arc<MediaSessionGate>,
        outbound_tx: mpsc::Sender<MediaOutboundItem>,
        queue_metrics: Option<Arc<SendQueueMetrics>>,
        telemetry_tx: mpsc::Sender<WirelessStreamTelemetryUpdate>,
        provider_factory: Option<DesktopFrameProviderFactory>,
    ) -> Result<Self, String> {
        let capture_source = if params.is_virtual_display {
            DesktopWorkerCaptureSource::WaylandVirtualOutput(params.capture_config.clone())
        } else {
            DesktopWorkerCaptureSource::Auto(params.capture_config.clone())
        };
        Self::start_with_source(
            gpu_ctx,
            params,
            capture_source,
            media_gate,
            outbound_tx,
            queue_metrics,
            telemetry_tx,
            provider_factory,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_source(
        gpu_ctx: Arc<VulkanGpuContext>,
        params: DesktopStreamWorkerParams,
        capture_source: DesktopWorkerCaptureSource,
        media_gate: Arc<MediaSessionGate>,
        outbound_tx: mpsc::Sender<MediaOutboundItem>,
        queue_metrics: Option<Arc<SendQueueMetrics>>,
        telemetry_tx: mpsc::Sender<WirelessStreamTelemetryUpdate>,
        provider_factory: Option<DesktopFrameProviderFactory>,
    ) -> Result<Self, String> {
        let is_hevc = matches!(
            params.codec,
            VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit
        );
        let coded_w = if is_hevc {
            align_hevc_dim_64(params.visible_width)
        } else {
            params.visible_width.max(64) & !1
        };
        let coded_h = if is_hevc {
            align_hevc_dim_64(params.visible_height)
        } else {
            params.visible_height.max(64) & !1
        };

        let mut provider: Box<dyn DesktopFrameProvider> = match provider_factory {
            Some(factory) => factory(&gpu_ctx, params.visible_width, params.visible_height)?,
            None => {
                let src = match capture_source {
                    DesktopWorkerCaptureSource::Auto(cfg) => {
                        DesktopCaptureSource::open_auto(Arc::clone(&gpu_ctx), &cfg)
                    }
                    DesktopWorkerCaptureSource::WaylandVirtualOutput(cfg) => {
                        DesktopCaptureSource::open_wayland_output(Arc::clone(&gpu_ctx), &cfg)
                    }
                    DesktopWorkerCaptureSource::PortalVirtualPipeWire {
                        node_id,
                        pw_fd,
                        cursor_observer,
                    } => DesktopCaptureSource::open_pipewire_node(
                        Arc::clone(&gpu_ctx),
                        pw_fd,
                        node_id,
                        cursor_observer,
                    ),
                }
                .map_err(|err| format!("desktop capture source initialization failed: {err}"))?;
                Box::new(RealDesktopCaptureProvider { source: src })
            }
        };

        let mut enc_cfg = VideoEncoderConfig::new(
            params.codec,
            coded_w,
            coded_h,
            params.fps.max(1),
            u64::from(params.bitrate_kbps.max(500)) * 1_000,
        )
        // 桌面编码对齐官方 PC Full Range（VUI video_full_range_flag = 1 + BT.709 Full Range 矩阵）
        .with_color_range(VideoColorRange::Full);
        // S09 实测桌面 HEVC 无限 GOP（仅起流、切分辨率或收到 0xbd 0x01 时输出 IDR）
        enc_cfg.gop_size = 0;

        let mut encoder = VulkanVideoBackend::new(Arc::clone(&gpu_ctx), enc_cfg)
            .map_err(|err| format!("desktop hardware encoder initialization failed: {err}"))?;
        let mut preprocess = FramePreprocessPass::new(
            Arc::clone(&gpu_ctx),
            coded_w,
            coded_h,
            params.codec.required_input_format(),
        )
        .map_err(|err| format!("desktop GPU preprocess pipeline initialization failed: {err}"))?;
        preprocess.set_color_range(VideoColorRange::Full);

        let (cmd_tx, cmd_rx) = std_mpsc::channel::<DesktopWorkerCommand>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let idr_flag = Arc::new(AtomicBool::new(false));
        let applied_bitrate_kbps = Arc::new(AtomicU32::new(params.bitrate_kbps.max(500)));
        let stop_bg = Arc::clone(&stop_flag);
        let idr_bg = Arc::clone(&idr_flag);
        let applied_bitrate_bg = Arc::clone(&applied_bitrate_kbps);

        let display_id = params.display_id.clone();
        let thread = thread::Builder::new()
            .name(format!("pico-desktop-{}", params.display_id))
            .spawn(move || {
                let mut hmd_ch = params.hmd_video_channel;
                let mut vis_w = params.visible_width.max(64) & !1;
                let mut vis_h = params.visible_height.max(64) & !1;
                let mut cur_coded_w = coded_w;
                let mut cur_coded_h = coded_h;
                let mut cur_fps = params.fps.max(1);
                let mut target_kbps = params.bitrate_kbps;
                let mut active_tracks = params.active_video_tracks.max(1);
                let mut frame_index: u32 = 0;
                let mut total_pushed: u64 = 0;
                let mut rate_window = RateWindow::new();
                let mut last_telemetry_emit = Instant::now() - Duration::from_secs(1);
                let mut last_emitted_fps: f32 = 0.0;
                let mut last_emitted_kbps: u32 = 0;
                let mut awaiting_idr_since: Option<Instant> = None;

                while !stop_bg.load(Ordering::Acquire) {
                    if !media_gate.is_frame_authorized(params.session_gen) {
                        break;
                    }

                    // 处理切分辨率、切帧率、调码率或改通道热控制命令
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            DesktopWorkerCommand::Reconfigure {
                                visible_width,
                                visible_height,
                                fps,
                                bitrate_kbps,
                            } => {
                                let new_vis_w = visible_width.max(64) & !1;
                                let new_vis_h = visible_height.max(64) & !1;
                                let is_hevc = matches!(
                                    params.codec,
                                    VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit
                                );
                                let new_coded_w = if is_hevc {
                                    align_hevc_dim_64(new_vis_w)
                                } else {
                                    new_vis_w
                                };
                                let new_coded_h = if is_hevc {
                                    align_hevc_dim_64(new_vis_h)
                                } else {
                                    new_vis_h
                                };
                                let new_fps = fps.max(1);
                                let resolution_changed = new_vis_w != vis_w
                                    || new_vis_h != vis_h
                                    || new_coded_w != cur_coded_w
                                    || new_coded_h != cur_coded_h;
                                let fps_changed = new_fps != cur_fps;
                                let bitrate_changed = bitrate_kbps != target_kbps;

                                if resolution_changed {
                                    let fmt = params.codec.required_input_format();
                                    if let Err(err) =
                                        preprocess.reconfigure(new_coded_w, new_coded_h, fmt)
                                    {
                                        tracing::warn!(target: super::LOG_TARGET, ?err, "desktop preprocess hot resize failed");
                                        continue;
                                    }
                                    if let Err(err) =
                                        encoder.reconfigure(new_coded_w, new_coded_h, new_fps)
                                    {
                                        tracing::warn!(target: super::LOG_TARGET, ?err, "desktop encoder hot resize failed");
                                        continue;
                                    }
                                    vis_w = new_vis_w;
                                    vis_h = new_vis_h;
                                    cur_coded_w = new_coded_w;
                                    cur_coded_h = new_coded_h;
                                    cur_fps = new_fps;
                                    target_kbps = bitrate_kbps.max(500);
                                    let _ = encoder.update_bitrate(u64::from(target_kbps) * 1_000);
                                    applied_bitrate_bg.store(target_kbps, Ordering::Release);
                                    encoder.request_idr();
                                    awaiting_idr_since = Some(Instant::now());
                                    provider.notify_frame_needed(vis_w, vis_h);
                                    // S09 实证：仅当该轨目标可见/编码分辨率实际变化重建编码器时才将 frame_index 归零
                                    frame_index = 0;
                                } else {
                                    if fps_changed {
                                        if let Err(err) =
                                            encoder.reconfigure(cur_coded_w, cur_coded_h, new_fps)
                                        {
                                            tracing::warn!(
    target: super::LOG_TARGET,
                                                ?err,
                                                new_fps,
                                                "desktop encoder hot fps update failed"
                                            );
                                        } else {
                                            cur_fps = new_fps;
                                            // SPS/VUI time_scale 已刷新并请求 IDR，通知帧源平滑补发且绝不归零 frame_index
                                            provider.notify_frame_needed(vis_w, vis_h);
                                        }
                                    }
                                    if bitrate_changed {
                                        target_kbps = bitrate_kbps.max(500);
                                        let _ =
                                            encoder.update_bitrate(u64::from(target_kbps) * 1_000);
                                        applied_bitrate_bg.store(target_kbps, Ordering::Release);
                                    }
                                }
                            }
                            DesktopWorkerCommand::UpdateBitrate(bitrate_kbps) => {
                                let clamped_kbps = bitrate_kbps.max(500);
                                if clamped_kbps != target_kbps {
                                    target_kbps = clamped_kbps;
                                    if let Err(err) =
                                        encoder.update_bitrate(u64::from(clamped_kbps) * 1_000)
                                    {
                                        tracing::warn!(
    target: super::LOG_TARGET,
                                            ?err,
                                            target_kbps = clamped_kbps,
                                            display_id = %display_id,
                                            "desktop encoder online ABR bitrate update failed"
                                        );
                                    } else {
                                        applied_bitrate_bg.store(clamped_kbps, Ordering::Release);
                                        tracing::debug!(
    target: super::LOG_TARGET,
                                            target_kbps = clamped_kbps,
                                            display_id = %display_id,
                                            "applied online ABR bitrate update to desktop video encoder"
                                        );
                                    }
                                }
                            }
                            DesktopWorkerCommand::UpdateOutboundChannel(new_ch) => {
                                hmd_ch = new_ch;
                            }
                            DesktopWorkerCommand::UpdateActiveVideoTracks(tracks) => {
                                active_tracks = tracks.max(1);
                            }
                            DesktopWorkerCommand::SetPaintCursors(paint_cursors) => {
                                provider.set_paint_cursors(paint_cursors);
                            }
                        }
                    }

                    // S09 实证：收到逆向通道 0xbd 0x01 立即触发 IDR，进入 awaiting_idr 丢弃旧 P 帧，且不归零 frame_index
                    if idr_bg.swap(false, Ordering::AcqRel) {
                        encoder.request_idr();
                        awaiting_idr_since = Some(Instant::now());
                        provider.notify_frame_needed(vis_w, vis_h);
                    }

                    let captured = match provider.next_frame(Duration::from_millis(25)) {
                        Ok(Some(f)) => f,
                        Ok(None) => {
                            // 空闲期持续衰减帧率与码率；超过 1 秒无新帧时正确归零 push_fps 并上报。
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
                                        mode: ActiveStreamingMode::Desktop,
                                        display_id: Some(display_id.clone()),
                                        encoder_backend: "Vulkan Video".to_owned(),
                                        codec_name: codec_profile_display_name(params.codec)
                                            .to_owned(),
                                        visible_width: vis_w,
                                        visible_height: vis_h,
                                        coded_width: cur_coded_w,
                                        coded_height: cur_coded_h,
                                        active_video_tracks: active_tracks,
                                        push_fps,
                                        push_bitrate_kbps,
                                        target_bitrate_kbps: target_kbps,
                                        pushed_frame_count: total_pushed,
                                    });
                                }
                            }
                            continue;
                        }
                        Err(err) => {
                            tracing::warn!(target: super::LOG_TARGET, %err, "desktop capture source read error; stopping stream worker");
                            break;
                        }
                    };

                    if stop_bg.load(Ordering::Acquire)
                        || !media_gate.is_frame_authorized(params.session_gen)
                    {
                        break;
                    }

                    let capture_ts_ns = captured.timestamp_ns.as_ns().max(0) as u64;
                    let encode_start = Instant::now();
                    let copy_target = encoder.prepare_input_target();
                    let mut _uploaded_keepalive = None;

                    // GPU 信号量直连 Compute 预处理与 Vulkan Video 硬件编码（消除中间 CPU vkWaitForFences）
                    let pending_res = match &captured.backing {
                        CapturedFrameBacking::PooledDmaBuf {
                            image,
                            image_view,
                            vk_format,
                            swap_rb,
                            flip_y,
                            ..
                        } => {
                            let input = PreprocessInputSource::Single {
                                source: PreprocessTextureViewDesc {
                                    image: *image,
                                    cached_view: *image_view,
                                    format: *vk_format,
                                    array_layer: 0,
                                    src_rect: PreprocessSourceRect::FULL,
                                    current_layout: vk::ImageLayout::GENERAL,
                                },
                                swap_rb: *swap_rb,
                                flip_y: *flip_y,
                            };
                            preprocess.submit_frame_async(
                                &input,
                                Some((vis_w, vis_h)),
                                None,
                                Some(copy_target),
                            )
                        }
                        CapturedFrameBacking::ImportedDmaBuf {
                            imported,
                            swap_rb,
                            flip_y,
                        } => {
                            let input = PreprocessInputSource::Single {
                                source: PreprocessTextureViewDesc {
                                    image: imported.image,
                                    cached_view: Some(imported.view),
                                    format: imported.vk_format,
                                    array_layer: 0,
                                    src_rect: PreprocessSourceRect::FULL,
                                    current_layout: vk::ImageLayout::GENERAL,
                                },
                                swap_rb: *swap_rb,
                                flip_y: *flip_y,
                            };
                            preprocess.submit_frame_async(
                                &input,
                                Some((vis_w, vis_h)),
                                None,
                                Some(copy_target),
                            )
                        }
                        CapturedFrameBacking::CpuPixels {
                            pixels,
                            stride_bytes,
                            vk_format,
                            swap_rb,
                            flip_y,
                        } => match preprocess.upload_cpu_pixels(
                            pixels,
                            captured.width,
                            captured.height,
                            *stride_bytes,
                            *vk_format,
                        ) {
                            Ok(uploaded) => {
                                let input = PreprocessInputSource::Single {
                                    source: PreprocessTextureViewDesc {
                                        image: uploaded.image,
                                        cached_view: Some(uploaded.view),
                                        format: uploaded.format,
                                        array_layer: 0,
                                        src_rect: PreprocessSourceRect::FULL,
                                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                    },
                                    swap_rb: *swap_rb,
                                    flip_y: *flip_y,
                                };
                                let res = preprocess.submit_frame_async(
                                    &input,
                                    Some((vis_w, vis_h)),
                                    None,
                                    Some(copy_target),
                                );
                                _uploaded_keepalive = Some(uploaded);
                                res
                            }
                            Err(err) => Err(err),
                        },
                    };

                    let mut pending = match pending_res {
                        Ok(p) => p,
                        Err(err) => {
                            tracing::warn!(target: super::LOG_TARGET, ?err, "desktop frame GPU preprocess submit failed");
                            continue;
                        }
                    };

                    let pkt_res = encoder.encode_prepared_frame(capture_ts_ns as i64);
                    if pkt_res.is_ok() {
                        pending.mark_gpu_completed();
                    }
                    // encode_fence 完成后立刻释放预处理暂存与采集帧租约，归还 DMA-BUF 槽位给独立采集线程
                    drop(pending);
                    drop(_uploaded_keepalive);
                    drop(captured);

                    let pkt = match pkt_res {
                        Ok(p) => p,
                        Err(err) => {
                            tracing::warn!(target: super::LOG_TARGET, ?err, "desktop frame hardware encode failed");
                            continue;
                        }
                    };
                    if idr_bg.swap(false, Ordering::AcqRel) {
                        encoder.request_idr();
                        awaiting_idr_since = Some(Instant::now());
                        if let Some(m) = queue_metrics.as_deref() {
                            m.mark_channel_awaiting_idr(hmd_ch);
                        }
                    }
                    let was_awaiting_idr = awaiting_idr_since.is_some();
                    if should_drop_non_keyframe_while_awaiting_idr(
                        &mut awaiting_idr_since,
                        pkt.is_keyframe,
                        Instant::now(),
                    ) {
                        encoder.request_idr();
                        provider.notify_frame_needed(vis_w, vis_h);
                        continue;
                    }
                    if was_awaiting_idr
                        && awaiting_idr_since.is_none()
                        && !pkt.is_keyframe
                        && let Some(m) = queue_metrics.as_deref()
                    {
                        // 极端安全窗超时放行非关键帧时同步清除写队列 awaiting_idr，防止永久丢包死锁
                        m.clear_channel_awaiting_idr(hmd_ch);
                    }
                    let encode_ms =
                        encode_start.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                    let send_ts_ms = (MonotonicNs::now_non_negative_us() / 1_000) as u32;

                    let header = VideoFrameHeader::desktop(
                        frame_index,
                        capture_ts_ns,
                        send_ts_ms,
                        encode_ms,
                    );
                    let Some(mux_bytes) = encode_desktop_mux_or_request_idr(
                        hmd_ch,
                        &header,
                        &pkt.annex_b_data,
                        &mut encoder,
                    ) else {
                        continue;
                    };
                    let payload_bytes = mux_bytes.len();
                    match send_media_item_interruptible(
                        &outbound_tx,
                        queue_metrics.as_deref(),
                        MediaOutboundItem::VideoSingle {
                            media_epoch: params.media_epoch,
                            channel: hmd_ch,
                            is_keyframe: pkt.is_keyframe,
                            frame: mux_bytes,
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
                                "desktop outbound channel congested; dropped encoded frame and requested IDR"
                            );
                            encoder.request_idr();
                            awaiting_idr_since = Some(Instant::now());
                            if let Some(m) = queue_metrics.as_deref() {
                                m.mark_channel_awaiting_idr(hmd_ch);
                            }
                            continue;
                        }
                        MuxSendOutcome::Disconnected => break,
                    }

                    frame_index = frame_index.wrapping_add(1);
                    total_pushed = total_pushed.saturating_add(1);
                    let now = Instant::now();
                    rate_window.record(now, payload_bytes);

                    if !stop_bg.load(Ordering::Acquire)
                        && (total_pushed == 1
                            || last_telemetry_emit.elapsed() >= Duration::from_millis(250))
                    {
                        last_telemetry_emit = now;
                        let (push_fps, push_bitrate_kbps) = rate_window.snapshot(now);
                        last_emitted_fps = push_fps;
                        last_emitted_kbps = push_bitrate_kbps;
                        let _ = telemetry_tx.try_send(WirelessStreamTelemetryUpdate {
                            mode: ActiveStreamingMode::Desktop,
                            display_id: Some(display_id.clone()),
                            encoder_backend: "Vulkan Video".to_owned(),
                            codec_name: codec_profile_display_name(params.codec).to_owned(),
                            visible_width: vis_w,
                            visible_height: vis_h,
                            coded_width: cur_coded_w,
                            coded_height: cur_coded_h,
                            active_video_tracks: active_tracks,
                            push_fps,
                            push_bitrate_kbps,
                            target_bitrate_kbps: target_kbps,
                            pushed_frame_count: total_pushed,
                        });
                    }
                }
            })
            .map_err(|err| format!("failed to spawn desktop streaming thread: {err}"))?;

        Ok(Self {
            cmd_tx,
            stop_flag,
            idr_flag,
            applied_bitrate_kbps,
            thread: Some(thread),
        })
    }

    pub fn applied_bitrate_kbps(&self) -> u32 {
        self.applied_bitrate_kbps.load(Ordering::Acquire)
    }

    pub fn reconfigure(
        &self,
        visible_width: u32,
        visible_height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) {
        let _ = self.cmd_tx.send(DesktopWorkerCommand::Reconfigure {
            visible_width,
            visible_height,
            fps,
            bitrate_kbps,
        });
    }

    pub fn update_bitrate(&self, bitrate_kbps: u32) {
        let _ = self
            .cmd_tx
            .send(DesktopWorkerCommand::UpdateBitrate(bitrate_kbps));
    }

    pub fn update_outbound_channel(&self, hmd_video_channel: u8) {
        let _ = self
            .cmd_tx
            .send(DesktopWorkerCommand::UpdateOutboundChannel(
                hmd_video_channel,
            ));
    }

    pub fn update_active_video_tracks(&self, active_video_tracks: u32) {
        let _ = self
            .cmd_tx
            .send(DesktopWorkerCommand::UpdateActiveVideoTracks(
                active_video_tracks,
            ));
    }

    /// 热切换桌面视频主采集的内嵌光标开关（进入 `PCHActive` 态 B 关、退出恢复开）。
    pub fn set_paint_cursors(&self, paint_cursors: bool) {
        let _ = self
            .cmd_tx
            .send(DesktopWorkerCommand::SetPaintCursors(paint_cursors));
    }

    /// 收到逆向通道 `0xbd 0x01` 时调用：立即触发编码器输出 IDR 且不归零 `frame_index`。
    pub fn request_idr(&self) {
        self.idr_flag.store(true, Ordering::Release);
    }

    /// 通知工作线程退出并取出 `JoinHandle` 交由调用方在阻塞池异步回收，绝不阻塞 Tokio 主事件循环。
    pub fn stop_nonblocking(mut self) -> Option<JoinHandle<()>> {
        self.stop_flag.store(true, Ordering::Release);
        self.thread.take()
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DesktopWirelessWorker {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}
