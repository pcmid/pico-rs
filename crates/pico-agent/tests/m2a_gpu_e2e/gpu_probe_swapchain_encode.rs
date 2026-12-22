use ash::vk;
use pico_agent::capabilities::{probe_host_capabilities, probe_physical_displays};
use pico_agent::gpu_vulkan::{SwapchainExportKind, VulkanGpuContext};
use pico_agent::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessSourceRect, PreprocessTextureViewDesc,
};
use pico_agent::video_encoder::{
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VulkanVideoBackend,
};
use pico_ipc::control::{VideoCodecCapability, VideoEncoderBackendKind};

use crate::bitstream_verifier::LocalBitstreamVerifierSink;
use crate::harness::*;

// =============================================================================
// 测试 1：真实物理显示器探测 + NVENC 真实硬件 GUID 探测 + 可插拔后端占位边界
// =============================================================================

#[test]
fn real_host_physical_display_and_nvenc_guid_probe() {
    let displays = probe_physical_displays();
    assert!(!displays.is_empty(), "物理显示器探测不应返回空列表");
    for d in &displays {
        let wire = d.to_wire_display_info();
        let cur = wire
            .current_resolution
            .as_ref()
            .expect("current_resolution 不应为空");
        assert!(
            (cur.scale - 1.0).abs() < f64::EPSILON,
            "按阶段 1 实证线缆规范 current_resolution.scale 必须恒为 1.0，实际={}",
            cur.scale
        );
        assert!(cur.width >= 640.0 && cur.height >= 480.0);
        assert!(!wire.resolution_list.is_empty());

        for r in &wire.resolution_list {
            assert!(
                (r.scale - 1.0).abs() < f64::EPSILON,
                "resolution_list 中所有项 scale 必须恒为 1.0，实际={}",
                r.scale
            );
        }
        for pair in wire.resolution_list.windows(2) {
            let a = &pair[0];
            let b = &pair[1];
            let (aw, ah) = (a.width as u32, a.height as u32);
            let (bw, bh) = (b.width as u32, b.height as u32);
            assert_ne!((aw, ah), (bw, bh), "线缆模式列表存在重复分辨率: {a:?}");
            let key_a = (u64::from(aw) * u64::from(ah), aw, ah);
            let key_b = (u64::from(bw) * u64::from(bh), bw, bh);
            assert!(
                key_a >= key_b,
                "线缆模式列表未降序排列: {a:?} 排在 {b:?} 之前"
            );
        }
        eprintln!(
            "[physical_display] id={} name={} connector={} current={}x{}@{}Hz modes_count={} top3={:?}",
            d.display_id,
            d.display_name,
            d.connector_name,
            d.native_width,
            d.native_height,
            d.refresh_hz,
            d.modes.len(),
            &d.modes[..d.modes.len().min(3)]
        );
    }

    let caps = probe_host_capabilities();
    eprintln!(
        "[capabilities] backends={:?} codecs={:?} dma_buf={} opaque_fd={} sync_fd={} wl_image_copy={} wl_wlr_screencopy={} portal_sc={}",
        caps.video_and_memory.available_encoder_backends,
        caps.video_and_memory.supported_codecs,
        caps.video_and_memory.vulkan_external_memory_dma_buf,
        caps.video_and_memory.vulkan_external_memory_opaque_fd,
        caps.video_and_memory.vulkan_external_semaphore_fd,
        caps.desktop_portal.wayland_image_copy_capture,
        caps.desktop_portal.wayland_wlr_screencopy,
        caps.desktop_portal.screencast_monitor_source,
    );

    // 核验 P2-1：若探测出 Vulkan Video 编码后端，其上报的编码 Profile 与 VulkanVideoBackend::new 真实可用能力一致
    if caps
        .video_and_memory
        .available_encoder_backends
        .contains(&VideoEncoderBackendKind::VulkanVideo)
        && let Ok(ctx) = VulkanGpuContext::new_default()
        && ctx.video_encode_queue_family().is_some()
    {
        for (cap, profile) in [
            (VideoCodecCapability::H264, VideoCodecProfile::H264),
            (VideoCodecCapability::Hevc, VideoCodecProfile::Hevc8Bit),
            (
                VideoCodecCapability::Hevc10Bit,
                VideoCodecProfile::Hevc10Bit,
            ),
        ] {
            if caps.video_and_memory.supported_codecs.contains(&cap) {
                let test_cfg = VideoEncoderConfig::new(profile, 256, 256, 60, 4_000_000);
                assert!(
                    VulkanVideoBackend::new(ctx.clone(), test_cfg).is_ok(),
                    "HostCapabilities 上报了 Vulkan Video {cap:?}，但 VulkanVideoBackend::new 初始化失败"
                );
            }
        }
    }
}

// =============================================================================
// 测试 2：跨厂商 3 槽 OpenXR Swapchain 统一 OPAQUE_FD 导出 + 桌面捕获 DMA-BUF 独立可用
// =============================================================================

#[test]
fn real_gpu_swapchain_unified_opaque_fd_and_desktop_dmabuf_intact() {
    let _gpu_guard = GPU_E2E_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU，跳过真实 Swapchain 分配验证");
        return;
    };

    let sc1 = ctx
        .allocate_swapchain(
            512,
            512,
            vk::Format::R8G8B8A8_SRGB.as_raw() as u32,
            1,
            1,
            0x10,
            3,
        )
        .expect("单采样单图层 3 槽 Swapchain 分配应成功");
    assert_eq!(sc1.slots().len(), 3);
    let fds1 = sc1.dup_client_fds().expect("dup_client_fds 应成功");
    assert_eq!(fds1.len(), 3);
    assert_eq!(
        sc1.export_kind,
        SwapchainExportKind::OpaqueFd,
        "单采样单图层 OpenXR Swapchain 必须统一走 OpaqueFd 对齐 Monado/WiVRn: {:?}",
        sc1.export_kind
    );
    assert!(
        sc1.slots()
            .iter()
            .all(|s| s.desc.drm_format_modifier.is_none()),
        "OPAQUE_FD OpenXR Swapchain 槽位必须下发 drm_format_modifier: None"
    );
    eprintln!(
        "[swapchain_opaque_fd] uuid={:02x?} export_kind={:?} pitch={} size={}",
        ctx.device_uuid(),
        sc1.export_kind,
        sc1.slots()[0].desc.row_pitch,
        sc1.slots()[0].desc.memory_size
    );

    let sc2 = ctx
        .allocate_swapchain(
            512,
            512,
            vk::Format::R8G8B8A8_SRGB.as_raw() as u32,
            2,
            1,
            0x10,
            3,
        )
        .expect("多图层 3 槽 Swapchain 应走 OpaqueFd 分配成功");
    assert_eq!(sc2.slots().len(), 3);
    assert_eq!(sc2.export_kind, SwapchainExportKind::OpaqueFd);
    assert!(
        sc2.slots()
            .iter()
            .all(|s| s.desc.drm_format_modifier.is_none())
    );

    let sc3 = ctx
        .allocate_swapchain(
            512,
            512,
            vk::Format::R8G8B8A8_SRGB.as_raw() as u32,
            1,
            4,
            0x10,
            3,
        )
        .expect("MSAA 3 槽 Swapchain 应走 OpaqueFd 分配成功");
    assert_eq!(sc3.export_kind, SwapchainExportKind::OpaqueFd);
    assert!(
        sc3.slots()
            .iter()
            .all(|s| s.desc.drm_format_modifier.is_none())
    );
    eprintln!(
        "[swapchain_opaque_fd_variants] multilayer={:?} size={}, msaa4={:?} size={}",
        sc2.export_kind,
        sc2.slots()[0].desc.memory_size,
        sc3.export_kind,
        sc3.slots()[0].desc.memory_size
    );

    // 确认桌面捕获的 DMA-BUF 导出路径完全不受 OpenXR Swapchain 统一改走 OPAQUE_FD 影响
    if ctx.supports_dma_buf_modifier() {
        let desktop_dmabuf = ctx
            .allocate_exportable_dmabuf_image(256, 256, vk::Format::B8G8R8A8_UNORM, &[])
            .expect("桌面捕获可导出 DMA-BUF 路径必须保持完好");
        let dup_fd = desktop_dmabuf
            .dup_dmabuf_fd()
            .expect("桌面捕获 DMA-BUF dup_dmabuf_fd 应成功");
        drop(dup_fd);
        assert!(desktop_dmabuf.memory_size >= 256 * 256 * 4);
    }
}

// =============================================================================
// 测试 3：FramePreprocessPass + VulkanVideoBackend（H.264 / HEVC 8 / HEVC 10）+ 热 IDR/调码率/重建
// =============================================================================

#[test]
fn real_gpu_preprocess_and_vulkan_video_encode_h264_hevc8_hevc10_ffmpeg_verify() {
    let _gpu_guard = GPU_E2E_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if ctx.video_encode_queue_family().is_none() {
        eprintln!("[skip] 当前物理设备缺少 Vulkan Video 编码队列族");
        return;
    }
    if !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 ffmpeg，跳过解码校验");
        return;
    }

    let src_w = 640u32;
    let src_h = 360u32;
    let dst_w = 512u32;
    let dst_h = 288u32;

    let profiles = [
        (VideoCodecProfile::H264, "H.264-8bit-NV12"),
        (VideoCodecProfile::Hevc8Bit, "HEVC-8bit-NV12"),
        (VideoCodecProfile::Hevc10Bit, "HEVC-10bit-P010"),
    ];

    for (profile, label) in profiles {
        let mut cfg = VideoEncoderConfig::new(profile, dst_w, dst_h, 60, 6_000_000);
        cfg.gop_size = 30;

        let mut encoder = VulkanVideoBackend::new(ctx.clone(), cfg)
            .unwrap_or_else(|e| panic!("[{label}] 创建 VulkanVideoBackend 失败: {e}"));
        let mut preprocess =
            FramePreprocessPass::new(ctx.clone(), dst_w, dst_h, profile.required_input_format())
                .unwrap_or_else(|e| panic!("[{label}] 创建 FramePreprocessPass 失败: {e}"));
        let mut sink = LocalBitstreamVerifierSink::new();

        for frame_idx in 0..6u32 {
            if frame_idx == 3 {
                encoder
                    .update_bitrate(8_000_000)
                    .unwrap_or_else(|e| panic!("[{label}] update_bitrate 失败: {e}"));
                encoder.request_idr();
            }

            let rgba = build_four_quadrant_rgba(src_w, src_h, frame_idx);
            let uploaded = preprocess
                .upload_cpu_pixels(&rgba, src_w, src_h, src_w * 4, vk::Format::R8G8B8A8_UNORM)
                .unwrap_or_else(|e| panic!("[{label}] 上传测试纹理失败: {e}"));
            let copy_target = encoder.prepare_input_target();
            let mut released = false;
            preprocess
                .process_frame(
                    &PreprocessInputSource::Single {
                        source: PreprocessTextureViewDesc {
                            image: uploaded.image,
                            cached_view: Some(uploaded.view),
                            format: uploaded.format,
                            array_layer: 0,
                            src_rect: PreprocessSourceRect::FULL,
                            current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        },
                        swap_rb: false,
                        flip_y: false,
                    },
                    None,
                    Some(copy_target),
                    || {
                        released = true;
                    },
                )
                .unwrap_or_else(|e| panic!("[{label}] FramePreprocessPass 执行失败: {e}"));
            assert!(released, "[{label}] GPU 读取完成后必须触发上游槽位释放回调");

            let pkt = encoder
                .encode_prepared_frame(i64::from(frame_idx) * 16_666_667)
                .unwrap_or_else(|e| panic!("[{label}] 第 {frame_idx} 帧编码失败: {e}"));
            if frame_idx == 0 || frame_idx == 3 {
                assert!(
                    pkt.is_keyframe,
                    "[{label}] 第 {frame_idx} 帧应为 IDR 关键帧"
                );
            }
            assert!(!pkt.annex_b_data.is_empty());
            sink.push(pkt);
        }

        assert_eq!(sink.packet_count(), 6);
        assert_eq!(sink.keyframe_count(), 2);

        let decoded = sink
            .verify_with_ffmpeg()
            .unwrap_or_else(|e| panic!("[{label}] ffmpeg 解码校验失败: {e}"));
        eprintln!(
            "[{label}] tuning={:?} ql={:?} direct_storage={} encoded={} pkts ({} bytes), ffmpeg decoded={} frames, {}x{}, pix_fmt={} range={}",
            encoder.active_tuning_mode(),
            encoder.active_quality_level(),
            encoder.direct_storage_write_enabled(),
            sink.packet_count(),
            sink.total_bytes(),
            decoded.frames.len(),
            decoded.decoded_width,
            decoded.decoded_height,
            decoded.decoded_pix_fmt,
            decoded.decoded_color_range,
        );

        assert_eq!(decoded.frames.len(), 6);
        assert_eq!(decoded.decoded_width, dst_w);
        assert_eq!(decoded.decoded_height, dst_h);
        if profile.is_10bit() {
            assert!(decoded.decoded_pix_fmt.contains("10"));
        } else {
            assert!(!decoded.decoded_pix_fmt.contains("10"));
        }

        assert_quadrant_colors(&decoded.frames[0], &format!("{label}-f0"));
        assert_quadrant_colors(&decoded.frames[2], &format!("{label}-f2"));
        assert_quadrant_colors(&decoded.frames[5], &format!("{label}-f5"));

        // 验证动态重建输出分辨率
        let new_w = 640u32;
        let new_h = 360u32;
        preprocess
            .reconfigure(new_w, new_h, profile.required_input_format())
            .unwrap();
        encoder
            .reconfigure(new_w, new_h, encoder.config().fps)
            .unwrap();
        let mut sink_resized = LocalBitstreamVerifierSink::new();
        for frame_idx in 0..3u32 {
            let rgba = build_four_quadrant_rgba(src_w, src_h, frame_idx + 10);
            let uploaded = preprocess
                .upload_cpu_pixels(&rgba, src_w, src_h, src_w * 4, vk::Format::R8G8B8A8_UNORM)
                .unwrap();
            let copy_target = encoder.prepare_input_target();
            preprocess
                .process_frame(
                    &PreprocessInputSource::Single {
                        source: PreprocessTextureViewDesc {
                            image: uploaded.image,
                            cached_view: Some(uploaded.view),
                            format: uploaded.format,
                            array_layer: 0,
                            src_rect: PreprocessSourceRect::FULL,
                            current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        },
                        swap_rb: false,
                        flip_y: false,
                    },
                    None,
                    Some(copy_target),
                    || {},
                )
                .unwrap();
            let pkt = encoder
                .encode_prepared_frame(i64::from(frame_idx) * 16_666_667)
                .unwrap();
            sink_resized.push(pkt);
        }
        let decoded_resized = sink_resized.verify_with_ffmpeg().unwrap();
        assert_eq!(decoded_resized.frames.len(), 3);
        assert_eq!(decoded_resized.decoded_width, new_w);
        assert_eq!(decoded_resized.decoded_height, new_h);
        assert_quadrant_colors(&decoded_resized.frames[0], &format!("{label}-resized-f0"));
    }

    // 额外验证单次 Compute Dispatch 双目 SBS 左右眼拼接（左眼红 + 右眼蓝 -> 512x256 H.264 -> ffmpeg 逐像素均值校验）
    let eye_w = 256u32;
    let eye_h = 256u32;
    let sbs_w = 512u32;
    let sbs_h = 256u32;
    let mut left_rgba = vec![0u8; (eye_w * eye_h * 4) as usize];
    let mut right_rgba = vec![0u8; (eye_w * eye_h * 4) as usize];
    for px in left_rgba.as_chunks_mut::<4>().0 {
        *px = [235, 30, 30, 255];
    }
    for px in right_rgba.as_chunks_mut::<4>().0 {
        *px = [30, 60, 235, 255];
    }
    let mut sbs_pre = FramePreprocessPass::new(
        ctx.clone(),
        sbs_w,
        sbs_h,
        VideoCodecProfile::H264.required_input_format(),
    )
    .unwrap();
    let mut sbs_enc = VulkanVideoBackend::new(
        ctx.clone(),
        VideoEncoderConfig::new(VideoCodecProfile::H264, sbs_w, sbs_h, 60, 6_000_000),
    )
    .unwrap();
    let up_left = sbs_pre
        .upload_cpu_pixels(
            &left_rgba,
            eye_w,
            eye_h,
            eye_w * 4,
            vk::Format::R8G8B8A8_UNORM,
        )
        .unwrap();
    let up_right = sbs_pre
        .upload_cpu_pixels(
            &right_rgba,
            eye_w,
            eye_h,
            eye_w * 4,
            vk::Format::R8G8B8A8_UNORM,
        )
        .unwrap();
    let target = sbs_enc.prepare_input_target();
    sbs_pre
        .process_frame(
            &PreprocessInputSource::StereoSbs {
                left: PreprocessTextureViewDesc {
                    image: up_left.image,
                    cached_view: Some(up_left.view),
                    format: up_left.format,
                    array_layer: 0,
                    src_rect: PreprocessSourceRect::FULL,
                    current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                },
                right: PreprocessTextureViewDesc {
                    image: up_right.image,
                    cached_view: Some(up_right.view),
                    format: up_right.format,
                    array_layer: 0,
                    src_rect: PreprocessSourceRect::FULL,
                    current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                },
                swap_rb: false,
                flip_y: false,
            },
            None,
            Some(target),
            || {},
        )
        .unwrap();
    let sbs_pkt = sbs_enc.encode_prepared_frame(0).unwrap();
    let mut sbs_sink = LocalBitstreamVerifierSink::new();
    sbs_sink.push(sbs_pkt);
    let sbs_dec = sbs_sink.verify_with_ffmpeg().unwrap();
    assert_eq!(
        (sbs_dec.decoded_width, sbs_dec.decoded_height),
        (sbs_w, sbs_h)
    );
    let left_mean = sbs_dec.frames[0].region_mean_rgb(32, 32, 224, 224);
    let right_mean = sbs_dec.frames[0].region_mean_rgb(288, 32, 480, 224);
    eprintln!("[StereoSbs-512x256] left_eye(Red)={left_mean:.1?} right_eye(Blue)={right_mean:.1?}");
    assert!(left_mean[0] > 180.0 && left_mean[2] < 85.0);
    assert!(right_mean[2] > 180.0 && right_mean[0] < 85.0);
}

// =============================================================================
// 测试 9（P1-3 回归）：长 GOP（>=30）不手插 IDR 连续编码 24 帧（跨越 16 帧边界）
//                      H.264 / HEVC-8 / HEVC-10 全量 ffmpeg 解码与四象限色块验证
// =============================================================================

#[test]
fn real_gpu_vulkan_video_long_gop_24_frames_wraparound_verify() {
    let _gpu_guard = GPU_E2E_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if ctx.video_encode_queue_family().is_none() {
        eprintln!("[skip] 当前物理设备缺少 Vulkan Video 编码队列族");
        return;
    }
    if !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 ffmpeg，跳过解码校验");
        return;
    }

    let src_w = 512u32;
    let src_h = 288u32;
    let dst_w = 512u32;
    let dst_h = 288u32;
    let frame_count = 24u32;

    for (profile, label) in [
        (VideoCodecProfile::H264, "LongGOP24-H.264"),
        (VideoCodecProfile::Hevc8Bit, "LongGOP24-HEVC-8bit"),
        (VideoCodecProfile::Hevc10Bit, "LongGOP24-HEVC-10bit"),
    ] {
        let mut cfg = VideoEncoderConfig::new(profile, dst_w, dst_h, 60, 6_000_000);
        cfg.gop_size = 36;

        let mut encoder = VulkanVideoBackend::new(ctx.clone(), cfg)
            .unwrap_or_else(|e| panic!("[{label}] 创建编码器失败: {e}"));
        let mut preprocess =
            FramePreprocessPass::new(ctx.clone(), dst_w, dst_h, profile.required_input_format())
                .unwrap_or_else(|e| panic!("[{label}] 创建预处理失败: {e}"));
        let mut sink = LocalBitstreamVerifierSink::new();

        for frame_idx in 0..frame_count {
            let rgba = build_four_quadrant_rgba(src_w, src_h, frame_idx);
            let uploaded = preprocess
                .upload_cpu_pixels(&rgba, src_w, src_h, src_w * 4, vk::Format::R8G8B8A8_UNORM)
                .unwrap();
            let copy_target = encoder.prepare_input_target();
            preprocess
                .process_frame(
                    &PreprocessInputSource::Single {
                        source: PreprocessTextureViewDesc {
                            image: uploaded.image,
                            cached_view: Some(uploaded.view),
                            format: uploaded.format,
                            array_layer: 0,
                            src_rect: PreprocessSourceRect::FULL,
                            current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        },
                        swap_rb: false,
                        flip_y: false,
                    },
                    None,
                    Some(copy_target),
                    || {},
                )
                .unwrap();
            let pkt = encoder
                .encode_prepared_frame(i64::from(frame_idx) * 16_666_667)
                .unwrap_or_else(|e| panic!("[{label}] 第 {frame_idx} 帧编码失败: {e}"));
            if frame_idx == 0 {
                assert!(pkt.is_keyframe, "[{label}] 第 0 帧必须是 IDR");
            }
            sink.push(pkt);
        }

        assert_eq!(sink.packet_count(), frame_count as usize);
        let decoded = sink
            .verify_with_ffmpeg()
            .unwrap_or_else(|e| panic!("[{label}] 24 帧长 GOP 码流 ffmpeg 解码失败: {e}"));
        assert_eq!(decoded.frames.len(), frame_count as usize);
        assert_eq!(
            (decoded.decoded_width, decoded.decoded_height),
            (dst_w, dst_h)
        );
        if profile.is_10bit() {
            assert!(decoded.decoded_pix_fmt.contains("10"));
        } else {
            assert!(!decoded.decoded_pix_fmt.contains("10"));
        }
        for check_idx in [0usize, 15, 16, 23] {
            assert_quadrant_colors(&decoded.frames[check_idx], &format!("{label}-f{check_idx}"));
        }
        eprintln!(
            "[{label}] encoded {frame_count} frames (gop={}, keyframes={}), ffmpeg decoded {} frames {}x{} pix_fmt={}",
            cfg.gop_size,
            sink.keyframe_count(),
            decoded.frames.len(),
            decoded.decoded_width,
            decoded.decoded_height,
            decoded.decoded_pix_fmt
        );
    }
}
