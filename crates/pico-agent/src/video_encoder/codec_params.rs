use std::ptr;

use ash::vk;

use super::types::{
    CodecParamCaps, H264_LOG2_MAX_FRAME_NUM_MINUS4, H264_LOG2_MAX_POC_LSB_MINUS4,
    H265_LOG2_MAX_POC_LSB_MINUS4, VideoCodecProfile, VideoEncoderConfig, VideoEncoderError,
};
use crate::preprocess::VideoColorRange;

#[allow(clippy::too_many_arguments)]
pub(super) fn create_codec_session_params(
    dev: &ash::Device,
    vq_dev: &ash::khr::video_queue::Device,
    ve_dev: &ash::khr::video_encode_queue::Device,
    video_session: vk::VideoSessionKHR,
    config: VideoEncoderConfig,
    coded_width: u32,
    coded_height: u32,
    param_caps: CodecParamCaps,
    quality_level: Option<u32>,
) -> Result<(vk::VideoSessionParametersKHR, Vec<u8>), VideoEncoderError> {
    match param_caps {
        CodecParamCaps::H264 {
            max_level_idc,
            std_syntax_flags,
            prefer_cabac,
        } => create_h264_session_params(
            dev,
            vq_dev,
            ve_dev,
            video_session,
            config,
            coded_width,
            coded_height,
            max_level_idc,
            std_syntax_flags,
            prefer_cabac,
            quality_level,
        ),
        CodecParamCaps::H265 {
            max_level_idc,
            ctb_sizes,
            transform_block_sizes,
            std_syntax_flags,
        } => create_h265_session_params(
            dev,
            vq_dev,
            ve_dev,
            video_session,
            config,
            coded_width,
            coded_height,
            max_level_idc,
            ctb_sizes,
            transform_block_sizes,
            std_syntax_flags,
            quality_level,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn create_h264_session_params(
    dev: &ash::Device,
    vq_dev: &ash::khr::video_queue::Device,
    ve_dev: &ash::khr::video_encode_queue::Device,
    video_session: vk::VideoSessionKHR,
    config: VideoEncoderConfig,
    coded_width: u32,
    coded_height: u32,
    max_level_idc: vk::native::StdVideoH264LevelIdc,
    std_syntax_flags: vk::VideoEncodeH264StdFlagsKHR,
    prefer_cabac: bool,
    quality_level: Option<u32>,
) -> Result<(vk::VideoSessionParametersKHR, Vec<u8>), VideoEncoderError> {
    let level_idc =
        max_level_idc.min(vk::native::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_5_1);

    let mut vui_flags: vk::native::StdVideoH264SpsVuiFlags = unsafe { std::mem::zeroed() };
    vui_flags.set_video_signal_type_present_flag(1);
    vui_flags.set_video_full_range_flag(u32::from(config.color_range == VideoColorRange::Full));
    vui_flags.set_color_description_present_flag(1);
    vui_flags.set_timing_info_present_flag(1);
    vui_flags.set_fixed_frame_rate_flag(1);

    let vui = vk::native::StdVideoH264SequenceParameterSetVui {
        flags: vui_flags,
        aspect_ratio_idc: 0,
        sar_width: 1,
        sar_height: 1,
        video_format: 5,             // Unspecified
        colour_primaries: 1,         // BT.709
        transfer_characteristics: 1, // BT.709
        matrix_coefficients: 1,      // BT.709
        num_units_in_tick: 1,
        time_scale: config.fps.saturating_mul(2),
        max_num_reorder_frames: 0,
        max_dec_frame_buffering: 1,
        chroma_sample_loc_type_top_field: 0,
        chroma_sample_loc_type_bottom_field: 0,
        reserved1: 0,
        pHrdParameters: ptr::null(),
    };

    let crop_right = (coded_width.saturating_sub(config.width)) / 2;
    let crop_bottom = (coded_height.saturating_sub(config.height)) / 2;
    let has_crop = crop_right > 0 || crop_bottom > 0;

    let mut sps_flags: vk::native::StdVideoH264SpsFlags = unsafe { std::mem::zeroed() };
    sps_flags.set_direct_8x8_inference_flag(1);
    sps_flags.set_frame_mbs_only_flag(1);
    sps_flags.set_frame_cropping_flag(u32::from(has_crop));
    sps_flags.set_vui_parameters_present_flag(1);

    let sps = vk::native::StdVideoH264SequenceParameterSet {
        flags: sps_flags,
        profile_idc: vk::native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_MAIN,
        level_idc,
        chroma_format_idc:
            vk::native::StdVideoH264ChromaFormatIdc_STD_VIDEO_H264_CHROMA_FORMAT_IDC_420,
        seq_parameter_set_id: 0,
        bit_depth_luma_minus8: 0,
        bit_depth_chroma_minus8: 0,
        log2_max_frame_num_minus4: H264_LOG2_MAX_FRAME_NUM_MINUS4,
        pic_order_cnt_type: vk::native::StdVideoH264PocType_STD_VIDEO_H264_POC_TYPE_0,
        offset_for_non_ref_pic: 0,
        offset_for_top_to_bottom_field: 0,
        log2_max_pic_order_cnt_lsb_minus4: H264_LOG2_MAX_POC_LSB_MINUS4,
        num_ref_frames_in_pic_order_cnt_cycle: 0,
        max_num_ref_frames: 1,
        reserved1: 0,
        pic_width_in_mbs_minus1: (coded_width / 16).saturating_sub(1),
        pic_height_in_map_units_minus1: (coded_height / 16).saturating_sub(1),
        frame_crop_left_offset: 0,
        frame_crop_right_offset: crop_right,
        frame_crop_top_offset: 0,
        frame_crop_bottom_offset: crop_bottom,
        reserved2: 0,
        pOffsetForRefFrame: ptr::null(),
        pScalingLists: ptr::null(),
        pSequenceParameterSetVui: &raw const vui,
    };

    let mut pps_flags: vk::native::StdVideoH264PpsFlags = unsafe { std::mem::zeroed() };
    pps_flags.set_deblocking_filter_control_present_flag(1);
    let can_unset_cabac =
        std_syntax_flags.contains(vk::VideoEncodeH264StdFlagsKHR::ENTROPY_CODING_MODE_FLAG_UNSET);
    let can_set_cabac =
        std_syntax_flags.contains(vk::VideoEncodeH264StdFlagsKHR::ENTROPY_CODING_MODE_FLAG_SET);
    let use_cabac = if !prefer_cabac && can_unset_cabac {
        0
    } else if can_set_cabac || !can_unset_cabac {
        1
    } else {
        0
    };
    pps_flags.set_entropy_coding_mode_flag(use_cabac);

    let pps = vk::native::StdVideoH264PictureParameterSet {
        flags: pps_flags,
        seq_parameter_set_id: 0,
        pic_parameter_set_id: 0,
        num_ref_idx_l0_default_active_minus1: 0,
        num_ref_idx_l1_default_active_minus1: 0,
        weighted_bipred_idc: 0,
        pic_init_qp_minus26: 0,
        pic_init_qs_minus26: 0,
        chroma_qp_index_offset: 0,
        second_chroma_qp_index_offset: 0,
        pScalingLists: ptr::null(),
    };

    let sps_arr = [sps];
    let pps_arr = [pps];
    let add_info = vk::VideoEncodeH264SessionParametersAddInfoKHR::default()
        .std_sp_ss(&sps_arr)
        .std_pp_ss(&pps_arr);
    let mut h264_params_ci = vk::VideoEncodeH264SessionParametersCreateInfoKHR::default()
        .max_std_sps_count(1)
        .max_std_pps_count(1)
        .parameters_add_info(&add_info);
    let mut ql_info =
        vk::VideoEncodeQualityLevelInfoKHR::default().quality_level(quality_level.unwrap_or(0));
    let mut params_ci = vk::VideoSessionParametersCreateInfoKHR::default()
        .video_session(video_session)
        .push_next(&mut h264_params_ci);
    if quality_level.is_some() {
        params_ci = params_ci.push_next(&mut ql_info);
    }

    let mut params = vk::VideoSessionParametersKHR::null();
    let rc = unsafe {
        (vq_dev.fp().create_video_session_parameters_khr)(
            dev.handle(),
            &params_ci,
            ptr::null(),
            &raw mut params,
        )
    };
    if rc != vk::Result::SUCCESS {
        return Err(VideoEncoderError::VkCall {
            op: "vkCreateVideoSessionParametersKHR(H264)",
            result: rc,
        });
    }

    let mut h264_get = vk::VideoEncodeH264SessionParametersGetInfoKHR::default()
        .write_std_sps(true)
        .write_std_pps(true)
        .std_sps_id(0)
        .std_pps_id(0);
    let get_info = vk::VideoEncodeSessionParametersGetInfoKHR::default()
        .video_session_parameters(params)
        .push_next(&mut h264_get);
    let mut feedback = vk::VideoEncodeSessionParametersFeedbackInfoKHR::default();
    let mut data_size = 0usize;
    let rc1 = unsafe {
        (ve_dev.fp().get_encoded_video_session_parameters_khr)(
            dev.handle(),
            &get_info,
            &mut feedback,
            &raw mut data_size,
            ptr::null_mut(),
        )
    };
    if rc1 != vk::Result::SUCCESS || data_size == 0 {
        unsafe {
            (vq_dev.fp().destroy_video_session_parameters_khr)(dev.handle(), params, ptr::null());
        }
        return Err(VideoEncoderError::VkCall {
            op: "vkGetEncodedVideoSessionParametersKHR(H264 size)",
            result: rc1,
        });
    }
    let mut header = vec![0u8; data_size];
    let rc2 = unsafe {
        (ve_dev.fp().get_encoded_video_session_parameters_khr)(
            dev.handle(),
            &get_info,
            &mut feedback,
            &raw mut data_size,
            header.as_mut_ptr().cast(),
        )
    };
    if rc2 != vk::Result::SUCCESS {
        unsafe {
            (vq_dev.fp().destroy_video_session_parameters_khr)(dev.handle(), params, ptr::null());
        }
        return Err(VideoEncoderError::VkCall {
            op: "vkGetEncodedVideoSessionParametersKHR(H264 data)",
            result: rc2,
        });
    }
    header.truncate(data_size);
    Ok((params, header))
}

#[allow(clippy::too_many_arguments)]
fn create_h265_session_params(
    dev: &ash::Device,
    vq_dev: &ash::khr::video_queue::Device,
    ve_dev: &ash::khr::video_encode_queue::Device,
    video_session: vk::VideoSessionKHR,
    config: VideoEncoderConfig,
    coded_width: u32,
    coded_height: u32,
    max_level_idc: vk::native::StdVideoH265LevelIdc,
    ctb_sizes: vk::VideoEncodeH265CtbSizeFlagsKHR,
    transform_block_sizes: vk::VideoEncodeH265TransformBlockSizeFlagsKHR,
    std_syntax_flags: vk::VideoEncodeH265StdFlagsKHR,
    quality_level: Option<u32>,
) -> Result<(vk::VideoSessionParametersKHR, Vec<u8>), VideoEncoderError> {
    let is_10bit = config.codec == VideoCodecProfile::Hevc10Bit;
    let profile_idc = if is_10bit {
        vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_10
    } else {
        vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN
    };
    let level_idc =
        max_level_idc.min(vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_1);

    // 动态根据硬件能力推导合法 CTB / TB log2 参数，并在合法范围内收紧变换树划分深度以降低 4K 单帧编码耗时
    let max_ctb_log2: u8 = if ctb_sizes.contains(vk::VideoEncodeH265CtbSizeFlagsKHR::TYPE_64) {
        6
    } else if ctb_sizes.contains(vk::VideoEncodeH265CtbSizeFlagsKHR::TYPE_32) {
        5
    } else {
        4
    };
    // 在驱动能力允许且编码尺寸满足 16px 对齐时，将最小编码块收紧为 16x16（log2=4），
    // 避免 4K 画面下硬件编码器对 8x8 CU 穷举划分导致单帧编码耗时暴涨约 3-4 倍。
    let min_cb_log2: u8 =
        if max_ctb_log2 >= 5 && coded_width.is_multiple_of(16) && coded_height.is_multiple_of(16) {
            4
        } else {
            3
        };
    let min_tb_log2: u8 =
        if transform_block_sizes.contains(vk::VideoEncodeH265TransformBlockSizeFlagsKHR::TYPE_4) {
            2
        } else {
            3
        };
    let max_tb_log2: u8 = if transform_block_sizes
        .contains(vk::VideoEncodeH265TransformBlockSizeFlagsKHR::TYPE_32)
    {
        5
    } else if transform_block_sizes.contains(vk::VideoEncodeH265TransformBlockSizeFlagsKHR::TYPE_16)
    {
        4
    } else {
        3
    }
    .min(max_ctb_log2);

    let mut ptl_flags: vk::native::StdVideoH265ProfileTierLevelFlags =
        unsafe { std::mem::zeroed() };
    ptl_flags.set_general_progressive_source_flag(1);
    ptl_flags.set_general_frame_only_constraint_flag(1);
    let ptl = vk::native::StdVideoH265ProfileTierLevel {
        flags: ptl_flags,
        general_profile_idc: profile_idc,
        general_level_idc: level_idc,
    };

    let mut dpb_mgr: vk::native::StdVideoH265DecPicBufMgr = unsafe { std::mem::zeroed() };
    dpb_mgr.max_dec_pic_buffering_minus1[0] = 1;
    dpb_mgr.max_num_reorder_pics[0] = 0;

    let mut vps_flags: vk::native::StdVideoH265VpsFlags = unsafe { std::mem::zeroed() };
    vps_flags.set_vps_temporal_id_nesting_flag(1);
    vps_flags.set_vps_sub_layer_ordering_info_present_flag(1);
    let vps = vk::native::StdVideoH265VideoParameterSet {
        flags: vps_flags,
        vps_video_parameter_set_id: 0,
        vps_max_sub_layers_minus1: 0,
        reserved1: 0,
        reserved2: 0,
        vps_num_units_in_tick: 1,
        vps_time_scale: config.fps,
        vps_num_ticks_poc_diff_one_minus1: 0,
        reserved3: 0,
        pDecPicBufMgr: &raw const dpb_mgr,
        pHrdParameters: ptr::null(),
        pProfileTierLevel: &raw const ptl,
    };

    let mut st_rps: vk::native::StdVideoH265ShortTermRefPicSet = unsafe { std::mem::zeroed() };
    st_rps.num_negative_pics = 1;
    st_rps.num_positive_pics = 0;
    st_rps.delta_poc_s0_minus1[0] = 0; // delta_poc = -1
    st_rps.used_by_curr_pic_s0_flag = 1;

    let mut vui_flags: vk::native::StdVideoH265SpsVuiFlags = unsafe { std::mem::zeroed() };
    vui_flags.set_video_signal_type_present_flag(1);
    vui_flags.set_video_full_range_flag(u32::from(config.color_range == VideoColorRange::Full));
    vui_flags.set_colour_description_present_flag(1);
    vui_flags.set_vui_timing_info_present_flag(1);
    let mut vui: vk::native::StdVideoH265SequenceParameterSetVui = unsafe { std::mem::zeroed() };
    vui.flags = vui_flags;
    vui.video_format = 5;
    vui.colour_primaries = 1; // BT.709
    vui.transfer_characteristics = 1; // BT.709
    vui.matrix_coeffs = 1; // BT.709
    vui.vui_num_units_in_tick = 1;
    vui.vui_time_scale = config.fps;

    let conf_right = (coded_width.saturating_sub(config.width)) / 2;
    let conf_bottom = (coded_height.saturating_sub(config.height)) / 2;
    let has_conf = conf_right > 0 || conf_bottom > 0;

    let mut sps_flags: vk::native::StdVideoH265SpsFlags = unsafe { std::mem::zeroed() };
    sps_flags.set_sps_temporal_id_nesting_flag(1);
    sps_flags.set_sps_sub_layer_ordering_info_present_flag(1);
    sps_flags.set_conformance_window_flag(u32::from(has_conf));
    // 关闭 strong_intra_smoothing 降低低延迟硬件编码的帧内搜索开销
    sps_flags.set_strong_intra_smoothing_enabled_flag(0);
    sps_flags.set_vui_parameters_present_flag(1);

    let bit_depth_minus8 = if is_10bit { 2 } else { 0 };
    let mut sps: vk::native::StdVideoH265SequenceParameterSet = unsafe { std::mem::zeroed() };
    sps.flags = sps_flags;
    sps.chroma_format_idc =
        vk::native::StdVideoH265ChromaFormatIdc_STD_VIDEO_H265_CHROMA_FORMAT_IDC_420;
    sps.pic_width_in_luma_samples = coded_width;
    sps.pic_height_in_luma_samples = coded_height;
    sps.sps_video_parameter_set_id = 0;
    sps.sps_max_sub_layers_minus1 = 0;
    sps.sps_seq_parameter_set_id = 0;
    sps.bit_depth_luma_minus8 = bit_depth_minus8;
    sps.bit_depth_chroma_minus8 = bit_depth_minus8;
    let tb_diff = max_tb_log2.saturating_sub(min_tb_log2);
    sps.log2_max_pic_order_cnt_lsb_minus4 = H265_LOG2_MAX_POC_LSB_MINUS4;
    sps.log2_min_luma_coding_block_size_minus3 = min_cb_log2 - 3;
    sps.log2_diff_max_min_luma_coding_block_size = max_ctb_log2.saturating_sub(min_cb_log2);
    sps.log2_min_luma_transform_block_size_minus2 = min_tb_log2 - 2;
    sps.log2_diff_max_min_luma_transform_block_size = tb_diff;
    sps.max_transform_hierarchy_depth_inter = tb_diff;
    sps.max_transform_hierarchy_depth_intra = tb_diff;
    sps.num_short_term_ref_pic_sets = 1;
    sps.num_long_term_ref_pics_sps = 0;
    sps.conf_win_left_offset = 0;
    sps.conf_win_right_offset = conf_right;
    sps.conf_win_top_offset = 0;
    sps.conf_win_bottom_offset = conf_bottom;
    sps.pProfileTierLevel = &raw const ptl;
    sps.pDecPicBufMgr = &raw const dpb_mgr;
    sps.pShortTermRefPicSet = &raw const st_rps;
    sps.pSequenceParameterSetVui = &raw const vui;

    let mut pps_flags: vk::native::StdVideoH265PpsFlags = unsafe { std::mem::zeroed() };
    pps_flags.set_deblocking_filter_control_present_flag(1);
    // 默认关闭 transform_skip_enabled_flag 以降低编码器搜索开销；仅在驱动明确禁止 UNSET 且强制要求 SET 时才开启
    if std_syntax_flags.contains(vk::VideoEncodeH265StdFlagsKHR::TRANSFORM_SKIP_ENABLED_FLAG_SET)
        && !std_syntax_flags
            .contains(vk::VideoEncodeH265StdFlagsKHR::TRANSFORM_SKIP_ENABLED_FLAG_UNSET)
    {
        pps_flags.set_transform_skip_enabled_flag(1);
    }
    let mut pps: vk::native::StdVideoH265PictureParameterSet = unsafe { std::mem::zeroed() };
    pps.flags = pps_flags;
    pps.pps_pic_parameter_set_id = 0;
    pps.pps_seq_parameter_set_id = 0;
    pps.sps_video_parameter_set_id = 0;
    pps.num_ref_idx_l0_default_active_minus1 = 0;
    pps.num_ref_idx_l1_default_active_minus1 = 0;
    pps.init_qp_minus26 = 0;
    pps.luma_bit_depth_entry_minus8 = bit_depth_minus8;
    pps.chroma_bit_depth_entry_minus8 = bit_depth_minus8;

    let vps_arr = [vps];
    let sps_arr = [sps];
    let pps_arr = [pps];
    let add_info = vk::VideoEncodeH265SessionParametersAddInfoKHR::default()
        .std_vp_ss(&vps_arr)
        .std_sp_ss(&sps_arr)
        .std_pp_ss(&pps_arr);
    let mut h265_params_ci = vk::VideoEncodeH265SessionParametersCreateInfoKHR::default()
        .max_std_vps_count(1)
        .max_std_sps_count(1)
        .max_std_pps_count(1)
        .parameters_add_info(&add_info);
    let mut ql_info =
        vk::VideoEncodeQualityLevelInfoKHR::default().quality_level(quality_level.unwrap_or(0));
    let mut params_ci = vk::VideoSessionParametersCreateInfoKHR::default()
        .video_session(video_session)
        .push_next(&mut h265_params_ci);
    if quality_level.is_some() {
        params_ci = params_ci.push_next(&mut ql_info);
    }

    let mut params = vk::VideoSessionParametersKHR::null();
    let rc = unsafe {
        (vq_dev.fp().create_video_session_parameters_khr)(
            dev.handle(),
            &params_ci,
            ptr::null(),
            &raw mut params,
        )
    };
    if rc != vk::Result::SUCCESS {
        return Err(VideoEncoderError::VkCall {
            op: "vkCreateVideoSessionParametersKHR(H265)",
            result: rc,
        });
    }

    let mut h265_get = vk::VideoEncodeH265SessionParametersGetInfoKHR::default()
        .write_std_vps(true)
        .write_std_sps(true)
        .write_std_pps(true)
        .std_vps_id(0)
        .std_sps_id(0)
        .std_pps_id(0);
    let get_info = vk::VideoEncodeSessionParametersGetInfoKHR::default()
        .video_session_parameters(params)
        .push_next(&mut h265_get);
    let mut feedback = vk::VideoEncodeSessionParametersFeedbackInfoKHR::default();
    let mut data_size = 0usize;
    let rc1 = unsafe {
        (ve_dev.fp().get_encoded_video_session_parameters_khr)(
            dev.handle(),
            &get_info,
            &mut feedback,
            &raw mut data_size,
            ptr::null_mut(),
        )
    };
    if rc1 != vk::Result::SUCCESS || data_size == 0 {
        unsafe {
            (vq_dev.fp().destroy_video_session_parameters_khr)(dev.handle(), params, ptr::null());
        }
        return Err(VideoEncoderError::VkCall {
            op: "vkGetEncodedVideoSessionParametersKHR(H265 size)",
            result: rc1,
        });
    }
    let mut header = vec![0u8; data_size];
    let rc2 = unsafe {
        (ve_dev.fp().get_encoded_video_session_parameters_khr)(
            dev.handle(),
            &get_info,
            &mut feedback,
            &raw mut data_size,
            header.as_mut_ptr().cast(),
        )
    };
    if rc2 != vk::Result::SUCCESS {
        unsafe {
            (vq_dev.fp().destroy_video_session_parameters_khr)(dev.handle(), params, ptr::null());
        }
        return Err(VideoEncoderError::VkCall {
            op: "vkGetEncodedVideoSessionParametersKHR(H265 data)",
            result: rc2,
        });
    }
    header.truncate(data_size);
    Ok((params, header))
}
