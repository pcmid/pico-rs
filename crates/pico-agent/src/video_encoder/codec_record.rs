use std::ptr;

use ash::vk;

use super::types::H265_MAX_POC_LSB;

#[allow(clippy::too_many_arguments)]
pub(super) fn record_h264_encode(
    ve_dev: &ash::khr::video_encode_queue::Device,
    cmd: vk::CommandBuffer,
    bitstream_buffer: vk::Buffer,
    bitstream_size: u64,
    src_pic_res: vk::VideoPictureResourceInfoKHR<'_>,
    setup_res: &vk::VideoPictureResourceInfoKHR<'_>,
    setup_slot_idx: i32,
    ref_slot: Option<(i32, &vk::VideoPictureResourceInfoKHR<'_>)>,
    is_idr: bool,
    idr_pic_id: u16,
    frame_num: u32,
    poc: i32,
    prev_is_idr: bool,
    prev_frame_num: u32,
    prev_poc: i32,
    constant_qp: i32,
) {
    let mut pic_flags: vk::native::StdVideoEncodeH264PictureInfoFlags =
        unsafe { std::mem::zeroed() };
    pic_flags.set_IdrPicFlag(u32::from(is_idr));
    pic_flags.set_is_reference(1);

    let mut ref_lists: vk::native::StdVideoEncodeH264ReferenceListsInfo =
        unsafe { std::mem::zeroed() };
    ref_lists.RefPicList0.fill(0xFF);
    ref_lists.RefPicList1.fill(0xFF);
    if let Some((r_idx, _)) = ref_slot {
        ref_lists.num_ref_idx_l0_active_minus1 = 0;
        ref_lists.RefPicList0[0] = r_idx as u8;
    }

    let std_pic = vk::native::StdVideoEncodeH264PictureInfo {
        flags: pic_flags,
        seq_parameter_set_id: 0,
        pic_parameter_set_id: 0,
        idr_pic_id,
        primary_pic_type: if is_idr {
            vk::native::StdVideoH264PictureType_STD_VIDEO_H264_PICTURE_TYPE_IDR
        } else {
            vk::native::StdVideoH264PictureType_STD_VIDEO_H264_PICTURE_TYPE_P
        },
        frame_num,
        PicOrderCnt: poc,
        temporal_id: 0,
        reserved1: [0; 3],
        pRefLists: if ref_slot.is_some() {
            &raw const ref_lists
        } else {
            ptr::null()
        },
    };

    let slice_flags: vk::native::StdVideoEncodeH264SliceHeaderFlags = unsafe { std::mem::zeroed() };
    let std_slice = vk::native::StdVideoEncodeH264SliceHeader {
        flags: slice_flags,
        first_mb_in_slice: 0,
        slice_type: if is_idr {
            vk::native::StdVideoH264SliceType_STD_VIDEO_H264_SLICE_TYPE_I
        } else {
            vk::native::StdVideoH264SliceType_STD_VIDEO_H264_SLICE_TYPE_P
        },
        slice_alpha_c0_offset_div2: 0,
        slice_beta_offset_div2: 0,
        slice_qp_delta: 0,
        reserved1: 0,
        cabac_init_idc: 0,
        disable_deblocking_filter_idc: 0,
        pWeightTable: ptr::null(),
    };

    let slice_entries = [vk::VideoEncodeH264NaluSliceInfoKHR::default()
        .constant_qp(constant_qp)
        .std_slice_header(&std_slice)];
    let mut h264_pic = vk::VideoEncodeH264PictureInfoKHR::default()
        .nalu_slice_entries(&slice_entries)
        .std_picture_info(&std_pic);

    let setup_std_ref = vk::native::StdVideoEncodeH264ReferenceInfo {
        flags: unsafe { std::mem::zeroed() },
        primary_pic_type: std_pic.primary_pic_type,
        FrameNum: frame_num,
        PicOrderCnt: poc,
        long_term_pic_num: 0,
        long_term_frame_idx: 0,
        temporal_id: 0,
    };
    let mut setup_dpb_info =
        vk::VideoEncodeH264DpbSlotInfoKHR::default().std_reference_info(&setup_std_ref);
    let setup_slot = vk::VideoReferenceSlotInfoKHR::default()
        .slot_index(setup_slot_idx)
        .picture_resource(setup_res)
        .push_next(&mut setup_dpb_info);

    let prev_std_ref = vk::native::StdVideoEncodeH264ReferenceInfo {
        flags: unsafe { std::mem::zeroed() },
        primary_pic_type: if prev_is_idr {
            vk::native::StdVideoH264PictureType_STD_VIDEO_H264_PICTURE_TYPE_IDR
        } else {
            vk::native::StdVideoH264PictureType_STD_VIDEO_H264_PICTURE_TYPE_P
        },
        FrameNum: prev_frame_num,
        PicOrderCnt: prev_poc,
        long_term_pic_num: 0,
        long_term_frame_idx: 0,
        temporal_id: 0,
    };
    let mut ref_dpb_info =
        vk::VideoEncodeH264DpbSlotInfoKHR::default().std_reference_info(&prev_std_ref);
    let mut ref_slots_vec = Vec::with_capacity(1);
    if let Some((r_idx, r_res)) = ref_slot {
        ref_slots_vec.push(
            vk::VideoReferenceSlotInfoKHR::default()
                .slot_index(r_idx)
                .picture_resource(r_res)
                .push_next(&mut ref_dpb_info),
        );
    }

    let mut enc_info = vk::VideoEncodeInfoKHR::default()
        .dst_buffer(bitstream_buffer)
        .dst_buffer_offset(0)
        .dst_buffer_range(bitstream_size)
        .src_picture_resource(src_pic_res)
        .setup_reference_slot(&setup_slot)
        .push_next(&mut h264_pic);
    if !ref_slots_vec.is_empty() {
        enc_info = enc_info.reference_slots(&ref_slots_vec);
    }

    unsafe {
        (ve_dev.fp().cmd_encode_video_khr)(cmd, &enc_info);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_h265_encode(
    ve_dev: &ash::khr::video_encode_queue::Device,
    cmd: vk::CommandBuffer,
    bitstream_buffer: vk::Buffer,
    bitstream_size: u64,
    src_pic_res: vk::VideoPictureResourceInfoKHR<'_>,
    setup_res: &vk::VideoPictureResourceInfoKHR<'_>,
    setup_slot_idx: i32,
    ref_slot: Option<(i32, &vk::VideoPictureResourceInfoKHR<'_>)>,
    is_idr: bool,
    poc: i32,
    prev_is_idr: bool,
    prev_poc: i32,
    constant_qp: i32,
) {
    let mut pic_flags: vk::native::StdVideoEncodeH265PictureInfoFlags =
        unsafe { std::mem::zeroed() };
    pic_flags.set_is_reference(1);
    pic_flags.set_IrapPicFlag(u32::from(is_idr));
    pic_flags.set_pic_output_flag(1);
    pic_flags.set_short_term_ref_pic_set_sps_flag(0);

    let mut st_rps: vk::native::StdVideoH265ShortTermRefPicSet = unsafe { std::mem::zeroed() };
    if ref_slot.is_some() {
        let delta = (poc - prev_poc).rem_euclid(H265_MAX_POC_LSB).max(1) as u16;
        st_rps.num_negative_pics = 1;
        st_rps.num_positive_pics = 0;
        st_rps.delta_poc_s0_minus1[0] = delta - 1;
        st_rps.used_by_curr_pic_s0_flag = 1;
    }
    let lt_rps: vk::native::StdVideoEncodeH265LongTermRefPics = unsafe { std::mem::zeroed() };

    let mut ref_lists: vk::native::StdVideoEncodeH265ReferenceListsInfo =
        unsafe { std::mem::zeroed() };
    ref_lists.RefPicList0.fill(0xFF);
    ref_lists.RefPicList1.fill(0xFF);
    if let Some((r_idx, _)) = ref_slot {
        ref_lists.num_ref_idx_l0_active_minus1 = 0;
        ref_lists.RefPicList0[0] = r_idx as u8;
    }

    let std_pic = vk::native::StdVideoEncodeH265PictureInfo {
        flags: pic_flags,
        pic_type: if is_idr {
            vk::native::StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_IDR
        } else {
            vk::native::StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_P
        },
        sps_video_parameter_set_id: 0,
        pps_seq_parameter_set_id: 0,
        pps_pic_parameter_set_id: 0,
        short_term_ref_pic_set_idx: 0,
        PicOrderCntVal: poc,
        TemporalId: 0,
        reserved1: [0; 7],
        pRefLists: &raw const ref_lists,
        pShortTermRefPicSet: &raw const st_rps,
        pLongTermRefPics: &raw const lt_rps,
    };

    let mut slice_flags: vk::native::StdVideoEncodeH265SliceSegmentHeaderFlags =
        unsafe { std::mem::zeroed() };
    slice_flags.set_first_slice_segment_in_pic_flag(1);
    let std_slice = vk::native::StdVideoEncodeH265SliceSegmentHeader {
        flags: slice_flags,
        slice_type: if is_idr {
            vk::native::StdVideoH265SliceType_STD_VIDEO_H265_SLICE_TYPE_I
        } else {
            vk::native::StdVideoH265SliceType_STD_VIDEO_H265_SLICE_TYPE_P
        },
        slice_segment_address: 0,
        collocated_ref_idx: 0,
        MaxNumMergeCand: 5,
        slice_cb_qp_offset: 0,
        slice_cr_qp_offset: 0,
        slice_beta_offset_div2: 0,
        slice_tc_offset_div2: 0,
        slice_act_y_qp_offset: 0,
        slice_act_cb_qp_offset: 0,
        slice_act_cr_qp_offset: 0,
        slice_qp_delta: 0,
        reserved1: 0,
        pWeightTable: ptr::null(),
    };

    let slice_entries = [vk::VideoEncodeH265NaluSliceSegmentInfoKHR::default()
        .constant_qp(constant_qp)
        .std_slice_segment_header(&std_slice)];
    let mut h265_pic = vk::VideoEncodeH265PictureInfoKHR::default()
        .nalu_slice_segment_entries(&slice_entries)
        .std_picture_info(&std_pic);

    let setup_std_ref = vk::native::StdVideoEncodeH265ReferenceInfo {
        flags: unsafe { std::mem::zeroed() },
        pic_type: std_pic.pic_type,
        PicOrderCntVal: poc,
        TemporalId: 0,
    };
    let mut setup_dpb_info =
        vk::VideoEncodeH265DpbSlotInfoKHR::default().std_reference_info(&setup_std_ref);
    let setup_slot = vk::VideoReferenceSlotInfoKHR::default()
        .slot_index(setup_slot_idx)
        .picture_resource(setup_res)
        .push_next(&mut setup_dpb_info);

    let prev_std_ref = vk::native::StdVideoEncodeH265ReferenceInfo {
        flags: unsafe { std::mem::zeroed() },
        pic_type: if prev_is_idr {
            vk::native::StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_IDR
        } else {
            vk::native::StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_P
        },
        PicOrderCntVal: prev_poc,
        TemporalId: 0,
    };
    let mut ref_dpb_info =
        vk::VideoEncodeH265DpbSlotInfoKHR::default().std_reference_info(&prev_std_ref);
    let mut ref_slots_vec = Vec::with_capacity(1);
    if let Some((r_idx, r_res)) = ref_slot {
        ref_slots_vec.push(
            vk::VideoReferenceSlotInfoKHR::default()
                .slot_index(r_idx)
                .picture_resource(r_res)
                .push_next(&mut ref_dpb_info),
        );
    }

    let mut enc_info = vk::VideoEncodeInfoKHR::default()
        .dst_buffer(bitstream_buffer)
        .dst_buffer_offset(0)
        .dst_buffer_range(bitstream_size)
        .src_picture_resource(src_pic_res)
        .setup_reference_slot(&setup_slot)
        .push_next(&mut h265_pic);
    if !ref_slots_vec.is_empty() {
        enc_info = enc_info.reference_slots(&ref_slots_vec);
    }

    unsafe {
        (ve_dev.fp().cmd_encode_video_khr)(cmd, &enc_info);
    }
}
