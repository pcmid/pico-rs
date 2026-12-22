use std::sync::Arc;
use std::time::{Duration, Instant};

use ash::vk;
use pico_agent::desktop_capture::{
    CapturedDesktopFrame, CapturedFrameBacking, DesktopCaptureConfig, DesktopCaptureSource,
    DesktopCaptureTier,
};
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::media_gate::MediaSessionGate;
use pico_agent::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessOutputFormat, PreprocessSourceRect,
    PreprocessTextureViewDesc, UploadedCpuImage, VideoColorRange,
};
use pico_agent::video_encoder::{
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VulkanVideoBackend,
};
use pico_agent::wireless_stream::{
    DesktopFrameProvider, DesktopStreamWorkerParams, DesktopWirelessWorker,
    WirelessStreamTelemetryUpdate,
};
use pico_ipc::time::MonotonicNs;
use pico_protocol::media::{align_hevc_height_64, compute_desktop_bitrate_kbps};
use tokio::sync::mpsc;

use crate::bitstream_verifier::LocalBitstreamVerifierSink;

use super::harness::*;

// =============================================================================
// 测试 2：本机真实 GPU 4K60（3840x2160 -> 3840x2176, 81,920 kbps）连续动态变化画面压测
// + 端到端 DesktopWirelessWorker 持续推流实际帧率验证（绝不锁死 40.0 fps）
// + 只读 Wayland ext-image-copy-capture-v1 3 槽并行采集+编码实测
// =============================================================================

#[test]
fn real_gpu_4k60_dynamic_hevc_full_range_latency_and_throughput_benchmark() {
    let _gpu_guard = PERF_GPU_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if !ctx.supports_vulkan_video_h265() {
        eprintln!("[skip] 当前 GPU 不支持 Vulkan Video HEVC");
        return;
    }

    let vis_w = 3840u32;
    let vis_h = 2160u32;
    let coded_h = align_hevc_height_64(vis_h);
    assert_eq!(coded_h, 2176);
    let bitrate_kbps = compute_desktop_bitrate_kbps(vis_w, vis_h, 60);
    assert_eq!(bitrate_kbps, 81_920);

    let mut cfg = VideoEncoderConfig::new(
        VideoCodecProfile::Hevc8Bit,
        vis_w,
        coded_h,
        60,
        u64::from(bitrate_kbps) * 1_000,
    )
    .with_color_range(VideoColorRange::Full);
    cfg.gop_size = 0; // 与桌面无线推流无限 GOP 一致

    let mut encoder =
        VulkanVideoBackend::new(Arc::clone(&ctx), cfg).expect("创建 4K HEVC 编码器失败");
    let mut preprocess = FramePreprocessPass::new(
        Arc::clone(&ctx),
        vis_w,
        coded_h,
        PreprocessOutputFormat::Nv12,
    )
    .expect("创建 4K 预处理管线失败");
    preprocess.set_color_range(VideoColorRange::Full);

    let probe = encoder.direct_storage_probe_info();
    eprintln!(
        "[4K60-bench] encoder_probe: coded={}x{} bitrate={}kbps tuning={:?} quality_level={:?} direct_storage_write={} rc_mode={:?} base_create={:?} base_usage={:?} probe_ok={} probed_create={:?} probed_usage={:?} selected_create={:?}",
        vis_w,
        coded_h,
        bitrate_kbps,
        encoder.active_tuning_mode(),
        encoder.active_quality_level(),
        encoder.direct_storage_write_enabled(),
        encoder.active_rate_control_mode(),
        probe.base_create_flags,
        probe.base_usage_flags,
        probe.probe_query_succeeded,
        probe.probed_create_flags,
        probe.probed_usage_flags,
        probe.selected_create_flags,
    );

    // 预生成 6 张互不相同的 4K 动态纹理驻留显存，模拟零拷贝 DMA-BUF 每帧变化画面
    const RING_LEN: usize = 6;
    let mut gpu_ring: Vec<UploadedCpuImage> = Vec::with_capacity(RING_LEN);
    for idx in 0..RING_LEN {
        let rgba = build_dynamic_4k_rgba(vis_w, vis_h, idx as u32);
        let uploaded = preprocess
            .upload_cpu_pixels(&rgba, vis_w, vis_h, vis_w * 4, vk::Format::R8G8B8A8_UNORM)
            .expect("预上传 4K 动态纹理失败");
        gpu_ring.push(uploaded);
    }

    // 预热 6 帧（避开冷启动时钟爬坡）
    for i in 0..6u32 {
        let src = &gpu_ring[(i as usize) % RING_LEN];
        let copy_target = encoder.prepare_input_target();
        let mut pending = preprocess
            .submit_frame_async(
                &PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: src.image,
                        cached_view: Some(src.view),
                        format: src.format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    },
                    swap_rb: false,
                    flip_y: false,
                },
                Some((vis_w, vis_h)),
                None,
                Some(copy_target),
            )
            .expect("预热提交失败");
        let _ = encoder
            .encode_prepared_frame(i64::from(i) * 16_666_667)
            .expect("预热编码失败");
        pending.mark_gpu_completed();
    }

    // 连续压测 120 帧（2 秒 4K60 动态变化画面）
    const BENCH_FRAMES: usize = 120;
    let mut frame_ms = Vec::with_capacity(BENCH_FRAMES);
    let mut pre_sub_sum = 0.0f64;
    let mut enc_sub_sum = 0.0f64;
    let mut enc_fin_sum = 0.0f64;
    let mut bytes_sum = 0usize;
    let mut verifier_sink = LocalBitstreamVerifierSink::new();
    encoder.request_idr();
    let total_start = Instant::now();
    for i in 0..BENCH_FRAMES {
        let src = &gpu_ring[i % RING_LEN];
        let t0 = Instant::now();
        let copy_target = encoder.prepare_input_target();
        let mut pending = preprocess
            .submit_frame_async(
                &PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: src.image,
                        cached_view: Some(src.view),
                        format: src.format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    },
                    swap_rb: false,
                    flip_y: false,
                },
                Some((vis_w, vis_h)),
                None,
                Some(copy_target),
            )
            .expect("4K 动态帧预处理失败");
        let t1 = Instant::now();
        let in_flight = encoder
            .submit_prepared_frame(((i + 6) as i64) * 16_666_667)
            .expect("4K 动态帧编码提交失败");
        let t2 = Instant::now();
        let pkt = encoder
            .finish_submitted_frame(in_flight)
            .expect("4K 动态帧编码回收失败");
        let t3 = Instant::now();
        pending.mark_gpu_completed();
        drop(pending);
        pre_sub_sum += t1.duration_since(t0).as_secs_f64() * 1000.0;
        enc_sub_sum += t2.duration_since(t1).as_secs_f64() * 1000.0;
        enc_fin_sum += t3.duration_since(t2).as_secs_f64() * 1000.0;
        bytes_sum += pkt.annex_b_data.len();
        frame_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        if i < 8 {
            verifier_sink.push(pkt);
        }
    }
    let total_elapsed = total_start.elapsed();
    let max_achievable_fps = (BENCH_FRAMES as f64) / total_elapsed.as_secs_f64();

    let mut sorted = frame_ms.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let avg_ms = frame_ms.iter().sum::<f64>() / (frame_ms.len() as f64);
    let p50_ms = percentile_ms(&sorted, 0.50);
    let p95_ms = percentile_ms(&sorted, 0.95);
    let p99_ms = percentile_ms(&sorted, 0.99);

    eprintln!(
        "[4K60-bench] 120 dynamic frames: avg={avg_ms:.2}ms (pre_sub={:.2}ms enc_sub={:.2}ms enc_fin={:.2}ms avg_bytes={}) P50={p50_ms:.2}ms P95={p95_ms:.2}ms P99={p99_ms:.2}ms max_fps={max_achievable_fps:.1} total={:.1}ms",
        pre_sub_sum / (BENCH_FRAMES as f64),
        enc_sub_sum / (BENCH_FRAMES as f64),
        enc_fin_sum / (BENCH_FRAMES as f64),
        bytes_sum / BENCH_FRAMES,
        total_elapsed.as_secs_f64() * 1000.0
    );

    // 验证 4K60 稳态：单帧平均耗时必须明显低于 16.67ms 帧预算，极限吞吐 >= 60 fps
    assert!(
        avg_ms < 16.67,
        "4K60 连续动态帧平均单帧耗时超过 16.67ms 帧预算: avg={avg_ms:.2}ms (P95={p95_ms:.2}ms)"
    );
    assert!(
        max_achievable_fps >= 60.0,
        "4K60 连续动态编码吞吐不足 60 fps: {max_achievable_fps:.1} fps"
    );

    // 抽样校验前 8 帧 4K 码流 Full Range 元数据与解码零告警
    if LocalBitstreamVerifierSink::ffmpeg_available() {
        let decoded = verifier_sink
            .verify_with_ffmpeg()
            .expect("4K HEVC 动态码流 ffmpeg 解码失败");
        assert_eq!(decoded.decoded_width, vis_w);
        assert_eq!(decoded.decoded_height, coded_h);
        assert_eq!(decoded.decoded_color_range, "pc");
        assert_eq!(decoded.frames.len(), 8);
        assert!(
            !decoded.ffmpeg_stderr.contains("[hevc @"),
            "4K HEVC 动态码流出现解码错误: {}",
            decoded.ffmpeg_stderr
        );
    }

    drop(gpu_ring);
    drop(preprocess);
    drop(encoder);

    // 额外通过 DesktopWirelessWorker 实测 60 Hz 节拍连续 4K 动态零拷贝推流（验证实际 push_fps ~60 fps，不再锁死 40.0 fps）
    struct PacedDynamic4kDmaBufProvider {
        _ctx: Arc<VulkanGpuContext>,
        ring: Vec<UploadedCpuImage>,
        next_idx: usize,
        frame_interval: Duration,
        next_deadline: Instant,
    }
    impl DesktopFrameProvider for PacedDynamic4kDmaBufProvider {
        fn next_frame(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<CapturedDesktopFrame>, String> {
            let now = Instant::now();
            if now < self.next_deadline {
                let wait = self.next_deadline.saturating_duration_since(now);
                if wait > timeout {
                    std::thread::sleep(timeout);
                    return Ok(None);
                }
                std::thread::sleep(wait);
            }
            let now = Instant::now();
            self.next_deadline = (self.next_deadline + self.frame_interval).max(now);
            let slot = &self.ring[self.next_idx % self.ring.len()];
            self.next_idx = self.next_idx.wrapping_add(1);
            Ok(Some(CapturedDesktopFrame {
                tier: DesktopCaptureTier::ExtImageCopyCapture,
                width: slot.width,
                height: slot.height,
                timestamp_ns: MonotonicNs::now(),
                damage_rects: Vec::new(),
                backing: CapturedFrameBacking::PooledDmaBuf {
                    image: slot.image,
                    image_view: Some(slot.view),
                    vk_format: slot.format,
                    swap_rb: false,
                    flip_y: false,
                    lease: None,
                    _keepalive: None,
                },
            }))
        }
    }

    let mut uploader =
        FramePreprocessPass::new(Arc::clone(&ctx), 256, 256, PreprocessOutputFormat::Nv12)
            .expect("创建纹理上传助手失败");
    let mut worker_ring = Vec::with_capacity(4);
    for idx in 0..4u32 {
        let rgba = build_dynamic_4k_rgba(vis_w, vis_h, idx + 100);
        worker_ring.push(
            uploader
                .upload_cpu_pixels(&rgba, vis_w, vis_h, vis_w * 4, vk::Format::R8G8B8A8_UNORM)
                .expect("上传 worker 4K 动态纹理失败"),
        );
    }
    drop(uploader);

    let media_gate = Arc::new(MediaSessionGate::new());
    let grant = media_gate.grant();
    let session_gen = grant.generation();
    let (out_tx, mut out_rx) =
        mpsc::channel::<pico_agent::protocol_session::MediaOutboundItem>(256);
    let (tel_tx, mut tel_rx) = mpsc::channel::<WirelessStreamTelemetryUpdate>(64);
    let provider_slot = std::sync::Mutex::new(Some(Box::new(PacedDynamic4kDmaBufProvider {
        _ctx: Arc::clone(&ctx),
        ring: worker_ring,
        next_idx: 0,
        frame_interval: Duration::from_nanos(16_666_667),
        next_deadline: Instant::now(),
    }) as Box<dyn DesktopFrameProvider>));
    let factory: pico_agent::wireless_stream::DesktopFrameProviderFactory =
        Arc::new(move |_ctx, _w, _h| {
            provider_slot
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| "provider already taken".to_owned())
        });
    let worker = DesktopWirelessWorker::start(
        Arc::clone(&ctx),
        DesktopStreamWorkerParams {
            session_gen,
            media_epoch: 0,
            display_id: "pico_phys_0".to_owned(),
            is_virtual_display: false,
            hmd_video_channel: 0x05,
            visible_width: vis_w,
            visible_height: vis_h,
            fps: 60,
            bitrate_kbps,
            codec: VideoCodecProfile::Hevc8Bit,
            active_video_tracks: 1,
            capture_config: DesktopCaptureConfig::default(),
        },
        Arc::clone(&media_gate),
        out_tx,
        None,
        tel_tx,
        Some(factory),
    )
    .expect("启动 4K60 DesktopWirelessWorker 失败");

    let stream_start = Instant::now();
    let mut received_frames = 0usize;
    let mut steady_push_fps = 0.0f32;
    let run_window = Duration::from_millis(2200);
    while stream_start.elapsed() < run_window {
        while out_rx.try_recv().is_ok() {
            received_frames += 1;
        }
        while let Ok(t) = tel_rx.try_recv() {
            if stream_start.elapsed() >= Duration::from_millis(1200) {
                steady_push_fps = steady_push_fps.max(t.push_fps);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let elapsed_s = stream_start.elapsed().as_secs_f64();
    let actual_fps = (received_frames as f64) / elapsed_s;
    worker.stop();

    eprintln!(
        "[4K60-worker] sustained 2.2s stream: received={received_frames} frames in {elapsed_s:.2}s -> actual_fps={actual_fps:.1} steady_telemetry_fps={steady_push_fps:.1}"
    );
    assert!(
        steady_push_fps >= 55.0,
        "DesktopWirelessWorker 4K60 连续动态推流稳态帧率未达到 ~60 fps（当前 {steady_push_fps:.1} fps，实际 {actual_fps:.1} fps）"
    );

    // 若当前 Wayland 会话支持 ext-image-copy-capture-v1，执行只读隔离 3 槽采集+编码实测（绝不改动宿主显示或活进程）
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && let Ok(mut src) =
            DesktopCaptureSource::open_auto(Arc::clone(&ctx), &DesktopCaptureConfig::default())
    {
        let mut wl_enc =
            VulkanVideoBackend::new(Arc::clone(&ctx), cfg).expect("Wayland 4K 编码器创建失败");
        let mut wl_pre = FramePreprocessPass::new(
            Arc::clone(&ctx),
            vis_w,
            coded_h,
            PreprocessOutputFormat::Nv12,
        )
        .expect("Wayland 4K 预处理创建失败");
        wl_pre.set_color_range(VideoColorRange::Full);
        let mut wl_encode_ms = Vec::new();
        let wl_start = Instant::now();
        while wl_start.elapsed() < Duration::from_millis(1200) && wl_encode_ms.len() < 80 {
            if let Ok(Some(frame)) = src.capture_next_frame(Duration::from_millis(40)) {
                let t0 = Instant::now();
                let copy_target = wl_enc.prepare_input_target();
                if let CapturedFrameBacking::PooledDmaBuf {
                    image,
                    image_view,
                    vk_format,
                    swap_rb,
                    flip_y,
                    ..
                } = &frame.backing
                {
                    let mut pending = wl_pre
                        .submit_frame_async(
                            &PreprocessInputSource::Single {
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
                            },
                            Some((vis_w, vis_h)),
                            None,
                            Some(copy_target),
                        )
                        .expect("Wayland 3 槽零拷贝预处理失败");
                    let _ = wl_enc
                        .encode_prepared_frame(frame.timestamp_ns.as_ns())
                        .expect("Wayland 3 槽零拷贝编码失败");
                    pending.mark_gpu_completed();
                    drop(pending);
                    wl_encode_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
                drop(frame);
            }
        }
        if !wl_encode_ms.is_empty() {
            let mut s = wl_encode_ms.clone();
            s.sort_by(|a, b| a.total_cmp(b));
            let wl_avg = wl_encode_ms.iter().sum::<f64>() / (wl_encode_ms.len() as f64);
            eprintln!(
                "[4K60-wayland-live] tier={:?} frames={} avg={wl_avg:.2}ms P50={:.2}ms P95={:.2}ms",
                src.tier(),
                wl_encode_ms.len(),
                percentile_ms(&s, 0.50),
                percentile_ms(&s, 0.95),
            );
        }
    }
}
