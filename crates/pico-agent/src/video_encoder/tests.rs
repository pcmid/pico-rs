use super::bitstream_verifier::LocalBitstreamVerifierSink;
use super::*;
use crate::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessSourceRect, PreprocessTextureViewDesc,
};

static VIDEO_ENCODER_GPU_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn direct_storage_image_plan_rejects_query_error() {
    let err = VideoEncoderError::Unsupported("query failed".to_owned());
    assert_eq!(resolve_direct_storage_image_plan(Err(&err)), None);
}

#[test]
fn direct_storage_image_plan_rejects_missing_mutable_format() {
    let props = vk::VideoFormatPropertiesKHR::default()
        .format(vk::Format::G8_B8R8_2PLANE_420_UNORM)
        .image_type(vk::ImageType::TYPE_2D)
        .image_tiling(vk::ImageTiling::OPTIMAL)
        .image_create_flags(vk::ImageCreateFlags::EXTENDED_USAGE)
        .image_usage_flags(
            vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::STORAGE,
        );
    assert_eq!(resolve_direct_storage_image_plan(Ok(&props)), None);
}

#[test]
fn direct_storage_image_plan_rejects_missing_storage_and_extended_usage() {
    let props = vk::VideoFormatPropertiesKHR::default()
        .format(vk::Format::G8_B8R8_2PLANE_420_UNORM)
        .image_type(vk::ImageType::TYPE_2D)
        .image_tiling(vk::ImageTiling::OPTIMAL)
        .image_create_flags(vk::ImageCreateFlags::MUTABLE_FORMAT)
        .image_usage_flags(vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR);
    assert_eq!(resolve_direct_storage_image_plan(Ok(&props)), None);
}

#[test]
fn direct_storage_image_plan_allows_native_storage_without_extended_usage() {
    let props = vk::VideoFormatPropertiesKHR::default()
        .format(vk::Format::G8_B8R8_2PLANE_420_UNORM)
        .image_type(vk::ImageType::TYPE_2D)
        .image_tiling(vk::ImageTiling::OPTIMAL)
        .image_create_flags(vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::DISJOINT)
        .image_usage_flags(
            vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::STORAGE,
        );
    let plan = resolve_direct_storage_image_plan(Ok(&props))
        .expect("native STORAGE + MUTABLE_FORMAT should be accepted");
    assert_eq!(plan.format, vk::Format::G8_B8R8_2PLANE_420_UNORM);
    assert_eq!(plan.tiling, vk::ImageTiling::OPTIMAL);
    assert_eq!(plan.create_flags, vk::ImageCreateFlags::MUTABLE_FORMAT);
    assert!(
        !plan
            .create_flags
            .contains(vk::ImageCreateFlags::EXTENDED_USAGE),
        "must not set EXTENDED_USAGE when driver did not declare it"
    );
    assert!(
        !plan.create_flags.contains(vk::ImageCreateFlags::DISJOINT),
        "must not enable unrelated driver-optional flags"
    );
    assert_eq!(
        plan.usage,
        vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::STORAGE
    );
}

#[test]
fn direct_storage_image_plan_allows_storage_via_extended_usage() {
    let props = vk::VideoFormatPropertiesKHR::default()
        .format(vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16)
        .image_type(vk::ImageType::TYPE_2D)
        .image_tiling(vk::ImageTiling::OPTIMAL)
        .image_create_flags(
            vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE,
        )
        .image_usage_flags(vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR);
    let plan = resolve_direct_storage_image_plan(Ok(&props))
        .expect("MUTABLE_FORMAT + EXTENDED_USAGE should permit STORAGE views");
    assert_eq!(
        plan.format,
        vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16
    );
    assert_eq!(
        plan.create_flags,
        vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE
    );
    assert_eq!(
        plan.usage,
        vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::STORAGE
    );
}

#[test]
fn direct_storage_image_plan_rejects_non_2d_or_missing_video_src_usage() {
    let non_2d = vk::VideoFormatPropertiesKHR::default()
        .format(vk::Format::G8_B8R8_2PLANE_420_UNORM)
        .image_type(vk::ImageType::TYPE_1D)
        .image_tiling(vk::ImageTiling::OPTIMAL)
        .image_create_flags(
            vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE,
        )
        .image_usage_flags(
            vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::STORAGE,
        );
    assert_eq!(resolve_direct_storage_image_plan(Ok(&non_2d)), None);

    let no_video_src = vk::VideoFormatPropertiesKHR::default()
        .format(vk::Format::G8_B8R8_2PLANE_420_UNORM)
        .image_type(vk::ImageType::TYPE_2D)
        .image_tiling(vk::ImageTiling::OPTIMAL)
        .image_create_flags(
            vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE,
        )
        .image_usage_flags(vk::ImageUsageFlags::STORAGE);
    assert_eq!(resolve_direct_storage_image_plan(Ok(&no_video_src)), None);
}

#[test]
fn real_gpu_direct_storage_probe_matches_driver_flags() {
    let _guard = VIDEO_ENCODER_GPU_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] no Vulkan GPU available");
        return;
    };
    if !ctx.supports_vulkan_video_h265() {
        eprintln!("[skip] Vulkan Video HEVC unsupported");
        return;
    }
    let cfg = VideoEncoderConfig::new(VideoCodecProfile::Hevc8Bit, 640, 384, 60, 8_000_000);
    let encoder = VulkanVideoBackend::new(Arc::clone(&ctx), cfg)
        .expect("failed to initialize HEVC encoder on real GPU");
    let probe = encoder.direct_storage_probe_info();
    eprintln!(
        "[gpu-direct-storage-probe] base_create={:?} base_usage={:?} probe_ok={} probed_type={:?} probed_tiling={:?} probed_create={:?} probed_usage={:?} selected_create={:?} enabled={}",
        probe.base_create_flags,
        probe.base_usage_flags,
        probe.probe_query_succeeded,
        probe.probed_image_type,
        probe.probed_image_tiling,
        probe.probed_create_flags,
        probe.probed_usage_flags,
        probe.selected_create_flags,
        probe.direct_storage_enabled,
    );
    assert_eq!(
        probe.direct_storage_enabled,
        encoder.direct_storage_write_enabled()
    );
    if let Some(selected) = probe.selected_create_flags {
        assert!(
            probe.probe_query_succeeded,
            "selected_create_flags must only be populated when STORAGE video format query succeeded"
        );
        let declared = probe
            .probed_create_flags
            .expect("probed_create_flags must be present when query succeeded");
        assert_eq!(
            selected & declared,
            selected,
            "selected create flags {selected:?} must be a subset of driver-declared flags {declared:?}"
        );
    } else {
        assert!(!probe.direct_storage_enabled);
    }
}

#[test]
fn video_encoder_submit_failure_preserves_session_state_and_recovers_semaphore() {
    let _guard = VIDEO_ENCODER_GPU_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] no Vulkan GPU available");
        return;
    };
    if !ctx.supports_vulkan_video_h265() {
        eprintln!("[skip] Vulkan Video HEVC unsupported");
        return;
    }

    let width = 640u32;
    let height = 384u32;
    let cfg = VideoEncoderConfig::new(VideoCodecProfile::Hevc8Bit, width, height, 60, 8_000_000)
        .with_color_range(VideoColorRange::Full);
    let mut encoder = VulkanVideoBackend::new(Arc::clone(&ctx), cfg)
        .expect("failed to create VulkanVideoBackend");
    let mut preprocess = FramePreprocessPass::new(
        Arc::clone(&ctx),
        width,
        height,
        PreprocessOutputFormat::Nv12,
    )
    .expect("failed to create FramePreprocessPass");
    preprocess.set_color_range(VideoColorRange::Full);

    let rgba = [40u8, 180, 220, 255].repeat((width * height) as usize);
    let uploaded = preprocess
        .upload_cpu_pixels(&rgba, width, height, width * 4, vk::Format::R8G8B8A8_UNORM)
        .expect("failed to upload test image");
    let input = PreprocessInputSource::Single {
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
    };

    let initial_ql_dirty = encoder.session.quality_level_dirty;
    assert!(!encoder.session.dpb_initialized);
    assert!(!encoder.session.session_reset_done);
    assert!(encoder.session.rate_control_dirty);
    assert_eq!(encoder.session.gop_frame_idx, 0);
    assert_eq!(encoder.session.idr_pic_id, 0);
    assert!(!encoder.is_encode_in_flight());

    let fault_stages = [
        "vkResetFences(video)",
        "vkResetCommandBuffer(video)",
        "vkBeginCommandBuffer(video)",
        "vkEndCommandBuffer(video)",
        "vkQueueSubmit(video)",
    ];

    for (idx, fault_op) in fault_stages.into_iter().enumerate() {
        let prev_sem = encoder.preprocess_done_sem;
        let copy_target = encoder.prepare_input_target();
        assert_eq!(copy_target.signal_semaphore, Some(prev_sem));
        let pending = preprocess
            .submit_frame_async(&input, None, None, Some(copy_target))
            .expect("preprocess submit_frame_async should succeed");

        let submit_res = encoder.submit_prepared_frame_with_hook(
            i64::try_from(idx).unwrap() * 16_666_667,
            |stage| {
                if stage == fault_op {
                    Err(VideoEncoderError::VkCall {
                        op: fault_op,
                        result: vk::Result::ERROR_OUT_OF_HOST_MEMORY,
                    })
                } else {
                    Ok(())
                }
            },
        );
        assert!(
            matches!(
                submit_res,
                Err(VideoEncoderError::VkCall { op, .. }) if op == fault_op
            ),
            "expected injected failure at {fault_op}, got {submit_res:?}"
        );
        drop(pending);

        assert!(
            !encoder.session.dpb_initialized,
            "dpb_initialized must remain false after failure at {fault_op}"
        );
        assert!(
            !encoder.session.session_reset_done,
            "session_reset_done must remain false after failure at {fault_op}"
        );
        assert_eq!(
            encoder.session.quality_level_dirty, initial_ql_dirty,
            "quality_level_dirty must remain untouched after failure at {fault_op}"
        );
        assert!(
            encoder.session.rate_control_dirty,
            "rate_control_dirty must remain true after failure at {fault_op}"
        );
        assert_eq!(
            encoder.session.gop_frame_idx, 0,
            "gop_frame_idx must remain 0 after failure at {fault_op}"
        );
        assert_eq!(
            encoder.session.idr_pic_id, 0,
            "idr_pic_id must remain 0 after failure at {fault_op}"
        );
        assert!(
            !encoder.is_encode_in_flight(),
            "encode_in_flight must remain false after failure at {fault_op}"
        );
        assert_ne!(
            encoder.preprocess_done_sem,
            vk::Semaphore::null(),
            "recovered semaphore must be valid after failure at {fault_op}"
        );
        assert_ne!(
            encoder.preprocess_done_sem, prev_sem,
            "signaled semaphore must be destroyed and recreated unsignaled after failure at {fault_op}"
        );
    }

    // 所有首次提交失败后，下一帧必须以全新的 unsignaled 信号量正常执行首帧 RESET + DPB 初始化并出 IDR
    let mut sink = LocalBitstreamVerifierSink::new();
    for frame_no in 0..2i64 {
        let copy_target = encoder.prepare_input_target();
        let mut pending = preprocess
            .submit_frame_async(&input, None, None, Some(copy_target))
            .expect("recovery frame preprocess submit should succeed");
        let pkt = encoder
            .encode_prepared_frame(frame_no * 16_666_667)
            .expect("recovery frame encode should succeed with clean RESET & semaphore");
        pending.mark_gpu_completed();
        drop(pending);

        assert!(!encoder.is_encode_in_flight());
        assert!(encoder.session.dpb_initialized);
        assert!(encoder.session.session_reset_done);
        assert!(!encoder.session.quality_level_dirty);
        assert!(!encoder.session.rate_control_dirty);
        if frame_no == 0 {
            assert!(pkt.is_keyframe, "first successful frame must be IDR");
        } else {
            assert!(!pkt.is_keyframe, "second frame should be P frame");
        }
        sink.push(pkt);
    }

    // 非首帧场景：热调码率 + 请求 IDR 时注入 vkQueueSubmit(video) 失败，验证脏位与计数器零污染
    let uses_rc =
        encoder.session.supported_rc_mode != vk::VideoEncodeRateControlModeFlagsKHR::DISABLED;
    let prev_qp = encoder.session.constant_qp;
    encoder.update_bitrate(12_000_000).unwrap();
    encoder.request_idr();
    if uses_rc {
        assert!(encoder.session.rate_control_dirty);
    } else {
        assert!(encoder.session.constant_qp >= prev_qp);
    }
    let saved_gop_idx = encoder.session.gop_frame_idx;
    let saved_idr_pic_id = encoder.session.idr_pic_id;
    let prev_sem = encoder.preprocess_done_sem;

    let copy_target = encoder.prepare_input_target();
    let pending = preprocess
        .submit_frame_async(&input, None, None, Some(copy_target))
        .expect("mid-stream preprocess submit should succeed");
    let err = encoder
        .submit_prepared_frame_with_hook(33_333_334, |stage| {
            if stage == "vkQueueSubmit(video)" {
                Err(VideoEncoderError::VkCall {
                    op: "vkQueueSubmit(video)",
                    result: vk::Result::ERROR_OUT_OF_HOST_MEMORY,
                })
            } else {
                Ok(())
            }
        })
        .expect_err("mid-stream injected submit failure should return Err");
    assert!(matches!(
        err,
        VideoEncoderError::VkCall {
            op: "vkQueueSubmit(video)",
            ..
        }
    ));
    drop(pending);

    if uses_rc {
        assert!(encoder.session.rate_control_dirty);
    }
    assert_eq!(encoder.session.gop_frame_idx, saved_gop_idx);
    assert_eq!(encoder.session.idr_pic_id, saved_idr_pic_id);
    assert!(encoder.is_force_idr_pending());
    assert!(!encoder.is_encode_in_flight());
    assert_ne!(encoder.preprocess_done_sem, prev_sem);

    // 恢复后下一帧正常消费 rate_control_dirty 并输出新 IDR
    let copy_target = encoder.prepare_input_target();
    let mut pending = preprocess
        .submit_frame_async(&input, None, None, Some(copy_target))
        .expect("post-fault preprocess submit should succeed");
    let pkt = encoder
        .encode_prepared_frame(50_000_000)
        .expect("post-fault IDR encode should succeed");
    pending.mark_gpu_completed();
    drop(pending);
    assert!(pkt.is_keyframe);
    assert!(!encoder.session.rate_control_dirty);
    assert!(!encoder.is_encode_in_flight());
    sink.push(pkt);

    if LocalBitstreamVerifierSink::ffmpeg_available() {
        let verified = sink
            .verify_with_ffmpeg()
            .expect("recovered bitstream must decode cleanly via ffmpeg");
        assert_eq!(verified.frames.len(), 3);
        assert!(
            !verified.ffmpeg_stderr.contains("[hevc @"),
            "ffmpeg reported HEVC warnings/errors: {}",
            verified.ffmpeg_stderr
        );
    }
}
