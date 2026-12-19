use std::ptr;

use ash::vk;

use super::codec_params::create_codec_session_params;
use super::images::{
    create_bitstream_buffer, create_video_image, query_matching_video_format,
    try_create_direct_storage_src_image,
};
use super::types::{
    CodecParamCaps, DpbStorage, OwnedVkImage, VideoCodecProfile, VideoEncoderConfig,
    VideoEncoderError, VideoSessionResources, align_up_u32, align_up_u64,
};
use crate::gpu_vulkan::VulkanGpuContext;

pub(super) fn create_video_session_resources(
    ctx: &VulkanGpuContext,
    video_queue_family: u32,
    vq_inst: &ash::khr::video_queue::Instance,
    ve_inst: &ash::khr::video_encode_queue::Instance,
    vq_dev: &ash::khr::video_queue::Device,
    ve_dev: &ash::khr::video_encode_queue::Device,
    config: VideoEncoderConfig,
) -> Result<VideoSessionResources, VideoEncoderError> {
    let dev = ctx.device();
    let phys = ctx.physical_device();

    let (codec_op, bit_depth, expected_fmt) = match config.codec {
        VideoCodecProfile::H264 => (
            vk::VideoCodecOperationFlagsKHR::ENCODE_H264,
            vk::VideoComponentBitDepthFlagsKHR::TYPE_8,
            vk::Format::G8_B8R8_2PLANE_420_UNORM,
        ),
        VideoCodecProfile::Hevc8Bit => (
            vk::VideoCodecOperationFlagsKHR::ENCODE_H265,
            vk::VideoComponentBitDepthFlagsKHR::TYPE_8,
            vk::Format::G8_B8R8_2PLANE_420_UNORM,
        ),
        VideoCodecProfile::Hevc10Bit => (
            vk::VideoCodecOperationFlagsKHR::ENCODE_H265,
            vk::VideoComponentBitDepthFlagsKHR::TYPE_10,
            vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16,
        ),
    };

    // 1) 动态探测驱动支持的低延迟调优模式（优先 ULTRA_LOW_LATENCY -> LOW_LATENCY -> DEFAULT）
    const TUNING_CANDIDATES: [vk::VideoEncodeTuningModeKHR; 3] = [
        vk::VideoEncodeTuningModeKHR::ULTRA_LOW_LATENCY,
        vk::VideoEncodeTuningModeKHR::LOW_LATENCY,
        vk::VideoEncodeTuningModeKHR::DEFAULT,
    ];

    let mut chosen_tuning: Option<vk::VideoEncodeTuningModeKHR> = None;
    let mut last_cap_err: Option<VideoEncoderError> = None;
    for candidate in TUNING_CANDIDATES {
        let mut usage_probe = vk::VideoEncodeUsageInfoKHR::default()
            .video_usage_hints(vk::VideoEncodeUsageFlagsKHR::STREAMING)
            .video_content_hints(vk::VideoEncodeContentFlagsKHR::DEFAULT)
            .tuning_mode(candidate);
        let mut h264_probe = vk::VideoEncodeH264ProfileInfoKHR::default()
            .std_profile_idc(vk::native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_MAIN);
        let mut h265_probe = vk::VideoEncodeH265ProfileInfoKHR::default().std_profile_idc(
            if config.codec == VideoCodecProfile::Hevc10Bit {
                vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_10
            } else {
                vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN
            },
        );
        let mut prof_probe = vk::VideoProfileInfoKHR::default()
            .video_codec_operation(codec_op)
            .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
            .luma_bit_depth(bit_depth)
            .chroma_bit_depth(bit_depth)
            .push_next(&mut usage_probe);
        match config.codec {
            VideoCodecProfile::H264 => {
                prof_probe = prof_probe.push_next(&mut h264_probe);
            }
            VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
                prof_probe = prof_probe.push_next(&mut h265_probe);
            }
        }
        let mut enc_caps_probe = vk::VideoEncodeCapabilitiesKHR::default();
        let mut h264_caps_probe = vk::VideoEncodeH264CapabilitiesKHR::default();
        let mut h265_caps_probe = vk::VideoEncodeH265CapabilitiesKHR::default();
        let mut caps_probe = vk::VideoCapabilitiesKHR::default().push_next(&mut enc_caps_probe);
        match config.codec {
            VideoCodecProfile::H264 => {
                caps_probe = caps_probe.push_next(&mut h264_caps_probe);
            }
            VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
                caps_probe = caps_probe.push_next(&mut h265_caps_probe);
            }
        }
        let rc = unsafe {
            (vq_inst.fp().get_physical_device_video_capabilities_khr)(
                phys,
                &prof_probe,
                &mut caps_probe,
            )
        };
        if rc != vk::Result::SUCCESS {
            last_cap_err = Some(VideoEncoderError::VkCall {
                op: "vkGetPhysicalDeviceVideoCapabilitiesKHR",
                result: rc,
            });
            continue;
        }
        let probe_slice = [prof_probe];
        let mut probe_list = vk::VideoProfileListInfoKHR::default().profiles(&probe_slice);
        if query_matching_video_format(
            vq_inst,
            phys,
            &mut probe_list,
            vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR,
            expected_fmt,
        )
        .is_ok()
            && query_matching_video_format(
                vq_inst,
                phys,
                &mut probe_list,
                vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR,
                expected_fmt,
            )
            .is_ok()
        {
            chosen_tuning = Some(candidate);
            break;
        }
    }

    let active_tuning_mode = match chosen_tuning {
        Some(t) => t,
        None => {
            return Err(last_cap_err.unwrap_or_else(|| {
                VideoEncoderError::Unsupported(
                    "no supported Vulkan Video encode tuning mode found".to_owned(),
                )
            }));
        }
    };

    let mut usage_info = vk::VideoEncodeUsageInfoKHR::default()
        .video_usage_hints(vk::VideoEncodeUsageFlagsKHR::STREAMING)
        .video_content_hints(vk::VideoEncodeContentFlagsKHR::DEFAULT)
        .tuning_mode(active_tuning_mode);

    let mut h264_prof = vk::VideoEncodeH264ProfileInfoKHR::default()
        .std_profile_idc(vk::native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_MAIN);
    let mut h265_prof = vk::VideoEncodeH265ProfileInfoKHR::default().std_profile_idc(
        if config.codec == VideoCodecProfile::Hevc10Bit {
            vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_10
        } else {
            vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN
        },
    );

    let mut profile = vk::VideoProfileInfoKHR::default()
        .video_codec_operation(codec_op)
        .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
        .luma_bit_depth(bit_depth)
        .chroma_bit_depth(bit_depth)
        .push_next(&mut usage_info);
    match config.codec {
        VideoCodecProfile::H264 => {
            profile = profile.push_next(&mut h264_prof);
        }
        VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
            profile = profile.push_next(&mut h265_prof);
        }
    }

    // 查询选定 Tuning 模式下的完整物理设备视频能力
    let mut enc_caps = vk::VideoEncodeCapabilitiesKHR::default();
    let mut h264_caps = vk::VideoEncodeH264CapabilitiesKHR::default();
    let mut h265_caps = vk::VideoEncodeH265CapabilitiesKHR::default();
    let mut video_caps = vk::VideoCapabilitiesKHR::default().push_next(&mut enc_caps);
    match config.codec {
        VideoCodecProfile::H264 => {
            video_caps = video_caps.push_next(&mut h264_caps);
        }
        VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
            video_caps = video_caps.push_next(&mut h265_caps);
        }
    }

    let cap_rc = unsafe {
        (vq_inst.fp().get_physical_device_video_capabilities_khr)(phys, &profile, &mut video_caps)
    };
    if cap_rc != vk::Result::SUCCESS {
        return Err(VideoEncoderError::VkCall {
            op: "vkGetPhysicalDeviceVideoCapabilitiesKHR",
            result: cap_rc,
        });
    }

    let gran_w = video_caps.picture_access_granularity.width.max(16);
    let gran_h = video_caps.picture_access_granularity.height.max(16);
    let min_coded_extent = video_caps.min_coded_extent;
    let max_coded_extent = video_caps.max_coded_extent;
    let max_dpb_slots = video_caps.max_dpb_slots;
    let max_active_reference_pictures = video_caps.max_active_reference_pictures;
    let std_hdr_ver = video_caps.std_header_version;
    let separate_dpb = video_caps
        .flags
        .contains(vk::VideoCapabilityFlagsKHR::SEPARATE_REFERENCE_IMAGES);
    let bitstream_align = video_caps
        .min_bitstream_buffer_size_alignment
        .max(video_caps.min_bitstream_buffer_offset_alignment)
        .max(4096);
    let _ = video_caps;

    // 1.5) 查询最快编码质量档位（quality_level = 0）属性与推荐参数
    let mut active_quality_level: Option<u32> = None;
    let mut h264_prefer_cabac = true;
    let mut ql_preferred_qp: Option<i32> = None;
    if enc_caps.max_quality_levels > 0 {
        let ql_query = vk::PhysicalDeviceVideoEncodeQualityLevelInfoKHR::default()
            .video_profile(&profile)
            .quality_level(0);
        let mut h264_ql_props = vk::VideoEncodeH264QualityLevelPropertiesKHR::default();
        let mut h265_ql_props = vk::VideoEncodeH265QualityLevelPropertiesKHR::default();
        let mut ql_props = vk::VideoEncodeQualityLevelPropertiesKHR::default();
        match config.codec {
            VideoCodecProfile::H264 => {
                ql_props = ql_props.push_next(&mut h264_ql_props);
            }
            VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
                ql_props = ql_props.push_next(&mut h265_ql_props);
            }
        }
        let ql_rc = unsafe {
            (ve_inst
                .fp()
                .get_physical_device_video_encode_quality_level_properties_khr)(
                phys,
                &ql_query,
                &mut ql_props,
            )
        };
        if ql_rc == vk::Result::SUCCESS {
            active_quality_level = Some(0);
            match config.codec {
                VideoCodecProfile::H264 => {
                    h264_prefer_cabac = h264_ql_props.preferred_std_entropy_coding_mode_flag != 0;
                    if h264_ql_props.preferred_constant_qp.qp_i > 0 {
                        ql_preferred_qp = Some(h264_ql_props.preferred_constant_qp.qp_i);
                    }
                }
                VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
                    if h265_ql_props.preferred_constant_qp.qp_i > 0 {
                        ql_preferred_qp = Some(h265_ql_props.preferred_constant_qp.qp_i);
                    }
                }
            }
        }
    }

    let coded_width = align_up_u32(config.width, gran_w);
    let coded_height = align_up_u32(config.height, gran_h);

    if coded_width < min_coded_extent.width
        || coded_height < min_coded_extent.height
        || coded_width > max_coded_extent.width
        || coded_height > max_coded_extent.height
    {
        return Err(VideoEncoderError::Unsupported(format!(
            "coded dimensions {coded_width}x{coded_height} out of hardware range {}x{}..={}x{}",
            min_coded_extent.width,
            min_coded_extent.height,
            max_coded_extent.width,
            max_coded_extent.height
        )));
    }

    // 2) 查询 SRC 与 DPB 图像格式支持
    let profiles_slice = [profile];
    let mut profile_list = vk::VideoProfileListInfoKHR::default().profiles(&profiles_slice);
    let src_fmt = query_matching_video_format(
        vq_inst,
        phys,
        &mut profile_list,
        vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR,
        expected_fmt,
    )?;
    let dpb_fmt = query_matching_video_format(
        vq_inst,
        phys,
        &mut profile_list,
        vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR,
        expected_fmt,
    )?;

    let dpb_slot_count = max_dpb_slots.clamp(1, 2);
    let max_active_refs = max_active_reference_pictures.min(1);

    // 3) 创建 VideoSession 并绑定全部所需显存段
    let session_ci = vk::VideoSessionCreateInfoKHR::default()
        .queue_family_index(video_queue_family)
        .video_profile(&profile)
        .picture_format(src_fmt.format)
        .max_coded_extent(vk::Extent2D {
            width: coded_width,
            height: coded_height,
        })
        .reference_picture_format(dpb_fmt.format)
        .max_dpb_slots(dpb_slot_count)
        .max_active_reference_pictures(max_active_refs)
        .std_header_version(&std_hdr_ver);

    struct SessionInitGuard<'a> {
        dev: &'a ash::Device,
        vq_dev: &'a ash::khr::video_queue::Device,
        video_session: Option<vk::VideoSessionKHR>,
        session_memories: Vec<vk::DeviceMemory>,
        session_params: Option<vk::VideoSessionParametersKHR>,
        src_image: Option<OwnedVkImage>,
        direct_y_view: Option<vk::ImageView>,
        direct_uv_view: Option<vk::ImageView>,
        dpb_separate: Vec<OwnedVkImage>,
        dpb_layered: Option<OwnedVkImage>,
        bitstream_buffer: Option<vk::Buffer>,
        bitstream_memory: Option<vk::DeviceMemory>,
        query_pool: Option<vk::QueryPool>,
    }
    impl Drop for SessionInitGuard<'_> {
        fn drop(&mut self) {
            unsafe {
                if let Some(qp) = self.query_pool.take() {
                    self.dev.destroy_query_pool(qp, None);
                }
                if let Some(buf) = self.bitstream_buffer.take() {
                    self.dev.destroy_buffer(buf, None);
                }
                if let Some(mem) = self.bitstream_memory.take() {
                    self.dev.free_memory(mem, None);
                }
            }
            if let Some(img) = self.dpb_layered.take() {
                img.destroy(self.dev);
            }
            for img in self.dpb_separate.drain(..).rev() {
                img.destroy(self.dev);
            }
            unsafe {
                if let Some(v) = self.direct_uv_view.take() {
                    self.dev.destroy_image_view(v, None);
                }
                if let Some(v) = self.direct_y_view.take() {
                    self.dev.destroy_image_view(v, None);
                }
            }
            if let Some(img) = self.src_image.take() {
                img.destroy(self.dev);
            }
            unsafe {
                if let Some(sp) = self.session_params.take() {
                    (self.vq_dev.fp().destroy_video_session_parameters_khr)(
                        self.dev.handle(),
                        sp,
                        ptr::null(),
                    );
                }
                if let Some(vs) = self.video_session.take() {
                    (self.vq_dev.fp().destroy_video_session_khr)(
                        self.dev.handle(),
                        vs,
                        ptr::null(),
                    );
                }
                for m in self.session_memories.drain(..).rev() {
                    self.dev.free_memory(m, None);
                }
            }
        }
    }

    let mut guard = SessionInitGuard {
        dev,
        vq_dev,
        video_session: None,
        session_memories: Vec::new(),
        session_params: None,
        src_image: None,
        direct_y_view: None,
        direct_uv_view: None,
        dpb_separate: Vec::new(),
        dpb_layered: None,
        bitstream_buffer: None,
        bitstream_memory: None,
        query_pool: None,
    };

    let mut video_session = vk::VideoSessionKHR::null();
    let sess_rc = unsafe {
        (vq_dev.fp().create_video_session_khr)(
            dev.handle(),
            &session_ci,
            ptr::null(),
            &raw mut video_session,
        )
    };
    if sess_rc != vk::Result::SUCCESS {
        return Err(VideoEncoderError::VkCall {
            op: "vkCreateVideoSessionKHR",
            result: sess_rc,
        });
    }
    guard.video_session = Some(video_session);

    let mut req_count = 0u32;
    let rc_cnt = unsafe {
        (vq_dev.fp().get_video_session_memory_requirements_khr)(
            dev.handle(),
            video_session,
            &raw mut req_count,
            ptr::null_mut(),
        )
    };
    if rc_cnt != vk::Result::SUCCESS {
        return Err(VideoEncoderError::VkCall {
            op: "vkGetVideoSessionMemoryRequirementsKHR(count)",
            result: rc_cnt,
        });
    }

    let mut mem_reqs = vec![vk::VideoSessionMemoryRequirementsKHR::default(); req_count as usize];
    if req_count > 0 {
        let rc_fill = unsafe {
            (vq_dev.fp().get_video_session_memory_requirements_khr)(
                dev.handle(),
                video_session,
                &raw mut req_count,
                mem_reqs.as_mut_ptr(),
            )
        };
        if rc_fill != vk::Result::SUCCESS {
            return Err(VideoEncoderError::VkCall {
                op: "vkGetVideoSessionMemoryRequirementsKHR(fill)",
                result: rc_fill,
            });
        }
    }

    let mut bind_infos = Vec::with_capacity(mem_reqs.len());
    for req in &mem_reqs {
        let mr = req.memory_requirements;
        let Some(mem_idx) = ctx
            .find_memory_type_index(mr.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| {
                ctx.find_memory_type_index(mr.memory_type_bits, vk::MemoryPropertyFlags::empty())
            })
        else {
            return Err(VideoEncoderError::Unsupported(
                "no compatible memory type found for video session".to_owned(),
            ));
        };
        let ai = vk::MemoryAllocateInfo::default()
            .allocation_size(mr.size)
            .memory_type_index(mem_idx);
        let mem = unsafe { dev.allocate_memory(&ai, None) }.map_err(|result| {
            VideoEncoderError::VkCall {
                op: "vkAllocateMemory(video_session)",
                result,
            }
        })?;
        guard.session_memories.push(mem);
        bind_infos.push(
            vk::BindVideoSessionMemoryInfoKHR::default()
                .memory_bind_index(req.memory_bind_index)
                .memory(mem)
                .memory_offset(0)
                .memory_size(mr.size),
        );
    }

    if !bind_infos.is_empty() {
        let bind_rc = unsafe {
            (vq_dev.fp().bind_video_session_memory_khr)(
                dev.handle(),
                video_session,
                bind_infos.len() as u32,
                bind_infos.as_ptr(),
            )
        };
        if bind_rc != vk::Result::SUCCESS {
            return Err(VideoEncoderError::VkCall {
                op: "vkBindVideoSessionMemoryKHR",
                result: bind_rc,
            });
        }
    }

    // 4) 创建会话参数（SPS/PPS/VPS）并导出标准 Annex-B 头部字节
    let param_caps = match config.codec {
        VideoCodecProfile::H264 => CodecParamCaps::H264 {
            max_level_idc: h264_caps.max_level_idc,
            std_syntax_flags: h264_caps.std_syntax_flags,
            prefer_cabac: h264_prefer_cabac,
        },
        VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => CodecParamCaps::H265 {
            max_level_idc: h265_caps.max_level_idc,
            ctb_sizes: h265_caps.ctb_sizes,
            transform_block_sizes: h265_caps.transform_block_sizes,
            std_syntax_flags: h265_caps.std_syntax_flags,
        },
    };
    let (session_params, header_annex_b) = create_codec_session_params(
        dev,
        vq_dev,
        ve_dev,
        video_session,
        config,
        coded_width,
        coded_height,
        param_caps,
        active_quality_level,
    )?;
    guard.session_params = Some(session_params);

    // 5) 动态探测编码输入多平面图像是否支持 STORAGE 直写零拷贝，不支持时自动回退 TRANSFER_DST 拷贝路径
    let input_fmt = config.codec.required_input_format();
    let (direct_res, direct_storage_probe) = try_create_direct_storage_src_image(
        ctx,
        vq_inst,
        coded_width,
        coded_height,
        src_fmt,
        input_fmt,
        &profiles_slice,
    );
    let direct_storage_write = if let Some((direct_img, y_view, uv_view)) = direct_res {
        guard.src_image = Some(direct_img);
        guard.direct_y_view = Some(y_view);
        guard.direct_uv_view = Some(uv_view);
        true
    } else {
        let src_image = create_video_image(
            ctx,
            coded_width,
            coded_height,
            1,
            src_fmt.format,
            src_fmt.image_create_flags,
            src_fmt.image_tiling,
            vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::TRANSFER_DST,
            &profiles_slice,
        )?;
        guard.src_image = Some(src_image);
        false
    };

    if separate_dpb {
        for _ in 0..dpb_slot_count {
            let img = create_video_image(
                ctx,
                coded_width,
                coded_height,
                1,
                dpb_fmt.format,
                dpb_fmt.image_create_flags,
                dpb_fmt.image_tiling,
                vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR,
                &profiles_slice,
            )?;
            guard.dpb_separate.push(img);
        }
    } else {
        let img = create_video_image(
            ctx,
            coded_width,
            coded_height,
            dpb_slot_count,
            dpb_fmt.format,
            dpb_fmt.image_create_flags,
            dpb_fmt.image_tiling,
            vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR,
            &profiles_slice,
        )?;
        guard.dpb_layered = Some(img);
    }

    let min_bs_bytes = (u64::from(coded_width) * u64::from(coded_height)).max(4 * 1024 * 1024);
    let bitstream_size = align_up_u64(min_bs_bytes, bitstream_align);
    let (bitstream_buffer, bitstream_memory) =
        create_bitstream_buffer(ctx, bitstream_size, &profiles_slice)?;
    guard.bitstream_buffer = Some(bitstream_buffer);
    guard.bitstream_memory = Some(bitstream_memory);

    let mut fb_ci = vk::QueryPoolVideoEncodeFeedbackCreateInfoKHR::default().encode_feedback_flags(
        vk::VideoEncodeFeedbackFlagsKHR::BITSTREAM_BUFFER_OFFSET
            | vk::VideoEncodeFeedbackFlagsKHR::BITSTREAM_BYTES_WRITTEN,
    );
    let mut profile_for_qp = profile;
    let qp_ci = vk::QueryPoolCreateInfo::default()
        .query_type(vk::QueryType::VIDEO_ENCODE_FEEDBACK_KHR)
        .query_count(1)
        .push_next(&mut profile_for_qp)
        .push_next(&mut fb_ci);
    let query_pool = unsafe { dev.create_query_pool(&qp_ci, None) }.map_err(|result| {
        VideoEncoderError::VkCall {
            op: "vkCreateQueryPool(video_feedback)",
            result,
        }
    })?;
    guard.query_pool = Some(query_pool);

    let video_session = guard.video_session.take().unwrap();
    let session_memories = std::mem::take(&mut guard.session_memories);
    let session_params = guard.session_params.take().unwrap();
    let src_image = guard.src_image.take().unwrap();
    let direct_y_view = guard.direct_y_view.take();
    let direct_uv_view = guard.direct_uv_view.take();
    let dpb = if separate_dpb {
        DpbStorage::Separate(std::mem::take(&mut guard.dpb_separate))
    } else {
        DpbStorage::Layered(guard.dpb_layered.take().unwrap())
    };
    let bitstream_buffer = guard.bitstream_buffer.take().unwrap();
    let bitstream_memory = guard.bitstream_memory.take().unwrap();
    let query_pool = guard.query_pool.take().unwrap();
    drop(guard);

    // 动态选择驱动支持的码率控制模式（优先 CBR -> VBR -> DISABLED）
    let supported_rc_mode = if enc_caps
        .rate_control_modes
        .contains(vk::VideoEncodeRateControlModeFlagsKHR::CBR)
    {
        vk::VideoEncodeRateControlModeFlagsKHR::CBR
    } else if enc_caps
        .rate_control_modes
        .contains(vk::VideoEncodeRateControlModeFlagsKHR::VBR)
    {
        vk::VideoEncodeRateControlModeFlagsKHR::VBR
    } else {
        vk::VideoEncodeRateControlModeFlagsKHR::DISABLED
    };
    let (min_qp, max_qp) = match config.codec {
        VideoCodecProfile::H264 => (h264_caps.min_qp, h264_caps.max_qp),
        VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
            (h265_caps.min_qp, h265_caps.max_qp)
        }
    };
    let base_qp = ql_preferred_qp.unwrap_or(24);
    let constant_qp = base_qp.clamp(min_qp, max_qp);

    tracing::info!(
        target: super::LOG_TARGET,
        codec = ?config.codec,
        width = config.width,
        height = config.height,
        coded_width,
        coded_height,
        fps = config.fps,
        bitrate_bps = config.bitrate_bps,
        color_range = ?config.color_range,
        tuning_mode = ?active_tuning_mode,
        quality_level = ?active_quality_level,
        direct_storage_write,
        direct_storage_probe_ok = direct_storage_probe.probe_query_succeeded,
        direct_storage_probed_create_flags = ?direct_storage_probe.probed_create_flags,
        direct_storage_probed_usage_flags = ?direct_storage_probe.probed_usage_flags,
        direct_storage_selected_create_flags = ?direct_storage_probe.selected_create_flags,
        rc_mode = ?supported_rc_mode,
        "initialized Vulkan Video encoder session"
    );

    Ok(VideoSessionResources {
        coded_width,
        coded_height,
        dpb_slot_count,
        max_active_refs,
        active_tuning_mode,
        active_quality_level,
        direct_storage_write,
        direct_storage_probe,
        supported_rc_mode,
        constant_qp,
        base_constant_qp: constant_qp,
        initial_bitrate_bps: config.bitrate_bps.max(500_000),
        min_qp,
        max_qp,
        param_caps,
        video_session,
        session_memories,
        session_params,
        header_annex_b,
        src_image,
        direct_y_view,
        direct_uv_view,
        dpb,
        bitstream_buffer,
        bitstream_memory,
        bitstream_size,
        query_pool,
        dpb_initialized: false,
        session_reset_done: false,
        quality_level_dirty: active_quality_level.is_some(),
        rate_control_dirty: true,
        frame_index: 0,
        gop_frame_idx: 0,
        idr_pic_id: 0,
        last_ref_slot: None,
        last_ref_is_idr: false,
        last_ref_frame_num: 0,
        last_ref_poc: 0,
    })
}
