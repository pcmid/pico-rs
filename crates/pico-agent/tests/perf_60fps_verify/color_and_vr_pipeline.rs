use std::sync::Arc;

use ash::vk;
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessOutputFormat, PreprocessSourceRect,
    PreprocessTextureViewDesc, VideoColorRange,
};
use pico_agent::video_encoder::{
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VulkanVideoBackend,
};
use pico_protocol::media::align_hevc_height_64;

use crate::bitstream_verifier::LocalBitstreamVerifierSink;

use super::harness::*;

// =============================================================================
// 测试 1：真实 GPU 桌面 HEVC Full Range（video_full_range_flag=1 + BT.709 Full Range）
// 与 VR Limited Range 解码色彩精度对比验证（含 64px 高度对齐底部黑边验证）
// =============================================================================

#[test]
fn real_gpu_desktop_hevc_full_range_and_vr_limited_range_color_accuracy() {
    let _gpu_guard = PERF_GPU_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if !ctx.supports_vulkan_video_h265() || !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 Vulkan Video HEVC 或 ffmpeg");
        return;
    }

    // 使用 640x360 可见尺寸 -> 640x384（64px 对齐），同时验证 Full Range 与底部对齐黑边填充。
    let vis_w = 640u32;
    let vis_h = 360u32;
    let coded_h = align_hevc_height_64(vis_h);
    assert_eq!(coded_h, 384);

    let chart = build_six_patch_color_chart_rgba(vis_w, vis_h);

    for (range, expected_tag, label) in [
        (VideoColorRange::Full, "pc", "Desktop-HEVC-FullRange"),
        (VideoColorRange::Limited, "tv", "VR-HEVC-LimitedRange"),
    ] {
        let cfg =
            VideoEncoderConfig::new(VideoCodecProfile::Hevc8Bit, vis_w, coded_h, 60, 12_000_000)
                .with_color_range(range);
        let mut encoder = VulkanVideoBackend::new(Arc::clone(&ctx), cfg)
            .unwrap_or_else(|e| panic!("[{label}] 创建编码器失败: {e}"));
        let mut preprocess = FramePreprocessPass::new(
            Arc::clone(&ctx),
            vis_w,
            coded_h,
            PreprocessOutputFormat::Nv12,
        )
        .unwrap_or_else(|e| panic!("[{label}] 创建预处理管线失败: {e}"));
        preprocess.set_color_range(range);

        let uploaded = preprocess
            .upload_cpu_pixels(&chart, vis_w, vis_h, vis_w * 4, vk::Format::R8G8B8A8_UNORM)
            .expect("上传校准图失败");
        let mut sink = LocalBitstreamVerifierSink::new();

        for i in 0..4u32 {
            let copy_target = encoder.prepare_input_target();
            let mut pending = preprocess
                .submit_frame_async(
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
                    Some((vis_w, vis_h)),
                    None,
                    Some(copy_target),
                )
                .unwrap_or_else(|e| panic!("[{label}] 异步预处理提交失败: {e}"));
            let pkt = encoder
                .encode_prepared_frame(i64::from(i) * 16_666_667)
                .unwrap_or_else(|e| panic!("[{label}] 编码失败: {e}"));
            pending.mark_gpu_completed();
            drop(pending);
            sink.push(pkt);
        }

        let annex_b = sink.concatenated_annex_b();
        if let Some(probed_range) = ffprobe_color_range(&annex_b, "hevc") {
            assert_eq!(
                probed_range, expected_tag,
                "[{label}] ffprobe 探测到 VUI color_range={probed_range}，预期 {expected_tag}"
            );
        }

        let decoded = sink
            .verify_with_ffmpeg()
            .unwrap_or_else(|e| panic!("[{label}] ffmpeg 解码失败: {e}"));
        assert_eq!(decoded.decoded_color_range, expected_tag);
        assert_eq!(decoded.decoded_width, vis_w);
        assert_eq!(decoded.decoded_height, coded_h);
        assert_eq!(decoded.frames.len(), 4);
        assert!(
            !decoded.ffmpeg_stderr.contains("[hevc @"),
            "[{label}] ffmpeg 解码产生 HEVC 告警/错误: {}",
            decoded.ffmpeg_stderr
        );

        // 核验 IDR (f0) 与 P 帧 (f3) 的 6 块颜色还原精度 + 底部 24px 对齐填充黑边
        for (fi, frame_label) in [(0usize, "f0-IDR"), (3usize, "f3-P")] {
            let f = &decoded.frames[fi];
            let black = f.region_mean_rgb(30, 30, 180, 150);
            let white = f.region_mean_rgb(240, 30, 390, 150);
            let gray = f.region_mean_rgb(460, 30, 610, 150);
            let red = f.region_mean_rgb(30, 210, 180, 330);
            let green = f.region_mean_rgb(240, 210, 390, 330);
            let blue = f.region_mean_rgb(460, 210, 610, 330);
            let pad_black = f.region_mean_rgb(32, vis_h + 4, vis_w - 32, coded_h - 4);

            eprintln!(
                "[{label}-{frame_label}] range={} black={black:.2?} white={white:.2?} gray={gray:.2?} red={red:.2?} green={green:.2?} blue={blue:.2?} pad={pad_black:.2?}",
                decoded.decoded_color_range
            );

            // 严格精度断言（黑 <= 3，白 >= 252，中灰 <= 5，三原色 <= 8，对齐黑边 <= 3）
            assert_rgb_close(
                black,
                [0.0, 0.0, 0.0],
                3.0,
                &format!("{label}-{frame_label}-black"),
            );
            assert_rgb_close(
                white,
                [255.0, 255.0, 255.0],
                3.0,
                &format!("{label}-{frame_label}-white"),
            );
            assert_rgb_close(
                gray,
                [128.0, 128.0, 128.0],
                5.0,
                &format!("{label}-{frame_label}-gray"),
            );
            assert_rgb_close(
                red,
                [255.0, 0.0, 0.0],
                8.0,
                &format!("{label}-{frame_label}-red"),
            );
            assert_rgb_close(
                green,
                [0.0, 255.0, 0.0],
                8.0,
                &format!("{label}-{frame_label}-green"),
            );
            assert_rgb_close(
                blue,
                [0.0, 0.0, 255.0],
                8.0,
                &format!("{label}-{frame_label}-blue"),
            );
            assert_rgb_close(
                pad_black,
                [0.0, 0.0, 0.0],
                3.0,
                &format!("{label}-{frame_label}-align64-pad"),
            );
        }
    }
}

// =============================================================================
// 测试 3：双目 VR 左右眼流水提交（异步预处理 + 双眼重叠提交 -> 双眼编码回收）正确性验证
// =============================================================================

#[test]
fn real_gpu_stereo_vr_pipelined_dual_eye_encode_verify() {
    let _gpu_guard = PERF_GPU_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if !ctx.supports_vulkan_video_h265() || !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 Vulkan Video HEVC 或 ffmpeg");
        return;
    }

    let eye_w = 512u32;
    let eye_h = 512u32;
    let cfg = VideoEncoderConfig::new(VideoCodecProfile::Hevc8Bit, eye_w, eye_h, 90, 20_000_000);
    let mut left_enc = VulkanVideoBackend::new(Arc::clone(&ctx), cfg).expect("左眼编码器失败");
    let mut right_enc = VulkanVideoBackend::new(Arc::clone(&ctx), cfg).expect("右眼编码器失败");
    let mut left_pre =
        FramePreprocessPass::new(Arc::clone(&ctx), eye_w, eye_h, PreprocessOutputFormat::Nv12)
            .expect("左眼预处理失败");
    let mut right_pre =
        FramePreprocessPass::new(Arc::clone(&ctx), eye_w, eye_h, PreprocessOutputFormat::Nv12)
            .expect("右眼预处理失败");

    // 左眼纯红，右眼纯蓝，验证流水重叠提交绝无左右眼串帧或 DPB 损坏
    let red_rgba = [240u8, 20, 20, 255].repeat((eye_w * eye_h) as usize);
    let blue_rgba = [20u8, 30, 240, 255].repeat((eye_w * eye_h) as usize);
    let left_tex = left_pre
        .upload_cpu_pixels(
            &red_rgba,
            eye_w,
            eye_h,
            eye_w * 4,
            vk::Format::R8G8B8A8_UNORM,
        )
        .expect("上传左眼纹理失败");
    let right_tex = right_pre
        .upload_cpu_pixels(
            &blue_rgba,
            eye_w,
            eye_h,
            eye_w * 4,
            vk::Format::R8G8B8A8_UNORM,
        )
        .expect("上传右眼纹理失败");

    let mut left_sink = LocalBitstreamVerifierSink::new();
    let mut right_sink = LocalBitstreamVerifierSink::new();

    for i in 0..8i64 {
        let pts = i * 11_111_111;
        // 1) 左眼预处理 + 左眼编码提交（不等待 Fence）
        let left_target = left_enc.prepare_input_target();
        let mut left_pending = left_pre
            .submit_frame_async(
                &PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: left_tex.image,
                        cached_view: Some(left_tex.view),
                        format: left_tex.format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    },
                    swap_rb: false,
                    flip_y: false,
                },
                None,
                None,
                Some(left_target),
            )
            .expect("左眼异步预处理提交失败");
        let left_inflight = left_enc
            .submit_prepared_frame(pts)
            .expect("左眼异步编码提交失败");

        // 2) 右眼紧接着预处理 + 右眼编码提交（与左眼 GPU 流水重叠）
        let right_target = right_enc.prepare_input_target();
        let mut right_pending = right_pre
            .submit_frame_async(
                &PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: right_tex.image,
                        cached_view: Some(right_tex.view),
                        format: right_tex.format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    },
                    swap_rb: false,
                    flip_y: false,
                },
                None,
                None,
                Some(right_target),
            )
            .expect("右眼异步预处理提交失败");
        let right_inflight = right_enc
            .submit_prepared_frame(pts)
            .expect("右眼异步编码提交失败");

        // 3) 依次回收双眼编码结果并标记预处理完成
        let lpkt = left_enc
            .finish_submitted_frame(left_inflight)
            .expect("回收左眼编码失败");
        left_pending.mark_gpu_completed();
        drop(left_pending);

        let rpkt = right_enc
            .finish_submitted_frame(right_inflight)
            .expect("回收右眼编码失败");
        right_pending.mark_gpu_completed();
        drop(right_pending);

        left_sink.push(lpkt);
        right_sink.push(rpkt);
    }

    let left_dec = left_sink.verify_with_ffmpeg().expect("左眼解码失败");
    let right_dec = right_sink.verify_with_ffmpeg().expect("右眼解码失败");
    assert_eq!(left_dec.frames.len(), 8);
    assert_eq!(right_dec.frames.len(), 8);
    assert!(!left_dec.ffmpeg_stderr.contains("[hevc @"));
    assert!(!right_dec.ffmpeg_stderr.contains("[hevc @"));

    let l_rgb = left_dec.frames[7].region_mean_rgb(64, 64, 448, 448);
    let r_rgb = right_dec.frames[7].region_mean_rgb(64, 64, 448, 448);
    assert!(
        l_rgb[0] > 200.0 && l_rgb[1] < 50.0 && l_rgb[2] < 50.0,
        "左眼 P 帧颜色异常: {l_rgb:?}"
    );
    assert!(
        r_rgb[2] > 200.0 && r_rgb[0] < 50.0 && r_rgb[1] < 60.0,
        "右眼 P 帧颜色异常: {r_rgb:?}"
    );
}
