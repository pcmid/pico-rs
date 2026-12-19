use ash::vk;

use super::backend::VulkanVideoBackend;
use super::codec_record::{record_h264_encode, record_h265_encode};
use super::types::{
    EncodedVideoPacket, H264_MAX_FRAME_NUM, H264_MAX_POC_LSB, H265_MAX_POC_LSB,
    InFlightVideoEncode, PendingSessionSubmitCommit, VideoCodecProfile, VideoEncoderError,
};

impl VulkanVideoBackend {
    /// 异步录制并提交一帧硬件视频编码命令（等待 `preprocess_done_sem`、完成后发 `encode_fence`），
    /// 不在 CPU 侧立即阻塞，供双目 VR 流水提交后调用 [`Self::finish_submitted_frame`] 回收码流。
    pub fn submit_prepared_frame(
        &mut self,
        pts_ns: i64,
    ) -> Result<InFlightVideoEncode, VideoEncoderError> {
        self.submit_prepared_frame_with_hook(pts_ns, |_| Ok(()))
    }

    pub(super) fn submit_prepared_frame_with_hook(
        &mut self,
        pts_ns: i64,
        on_stage: impl FnMut(&'static str) -> Result<(), VideoEncoderError>,
    ) -> Result<InFlightVideoEncode, VideoEncoderError> {
        match self.record_and_submit_prepared_frame(pts_ns, on_stage) {
            Ok((in_flight, commit)) => {
                self.session.apply_submit_commit(commit);
                self.encode_in_flight = true;
                Ok(in_flight)
            }
            Err(err) => {
                self.recover_preprocess_semaphore_after_submit_failure();
                Err(err)
            }
        }
    }

    /// 当 `submit_prepared_frame` 在 `vkQueueSubmit(video)` 成功前失败时，Compute 队列可能已提交或
    /// 即将 signal `preprocess_done_sem` 而视频队列并未消费它；必须先等 Compute 队列空闲再安全
    /// 销毁并重建未触发的二值信号量，避免下帧再次 signal 时违反 `VUID-vkQueueSubmit-pSignalSemaphores-00067`。
    fn recover_preprocess_semaphore_after_submit_failure(&mut self) {
        self.ctx.wait_graphics_compute_idle();
        self.encode_in_flight = false;
        let dev = self.ctx.device();
        match unsafe { dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) } {
            Ok(new_sem) => {
                let old_sem = std::mem::replace(&mut self.preprocess_done_sem, new_sem);
                unsafe {
                    dev.destroy_semaphore(old_sem, None);
                }
            }
            Err(result) => {
                tracing::error!(
                    target: super::LOG_TARGET,
                    ?result,
                    "failed to recreate preprocess_done_sem after video encode submit failure"
                );
            }
        }
    }

    /// 不可变借用 `self` 完成录制与 `vkQueueSubmit(video)`，由编译器静态保证在提交返回 `Ok(())`
    /// 前绝不修改 `self.session` 或 `self.encode_in_flight` 的任何状态字段。
    fn record_and_submit_prepared_frame(
        &self,
        pts_ns: i64,
        mut on_stage: impl FnMut(&'static str) -> Result<(), VideoEncoderError>,
    ) -> Result<(InFlightVideoEncode, PendingSessionSubmitCommit), VideoEncoderError> {
        let dev = self.ctx.device();
        // 当硬件 DPB 槽位不足 2 个或不支持活动参考帧时强制全 IDR 编码，
        // 严格避免同一 DPB 槽同时充当参考槽与重建槽（VUID-VkVideoBeginCodingInfoKHR-pPictureResource-07241）。
        let is_idr = self.force_idr_next
            || self.session.frame_index == 0
            || (self.config.gop_size > 0 && self.session.gop_frame_idx >= self.config.gop_size)
            || self.session.last_ref_slot.is_none()
            || self.session.dpb_slot_count < 2
            || self.session.max_active_refs == 0;

        let (setup_slot_idx, ref_slot_idx) = if is_idr {
            (0usize, None)
        } else {
            let prev = self.session.last_ref_slot.unwrap_or(0);
            let next = (prev + 1) % (self.session.dpb_slot_count as usize);
            (next, Some(prev))
        };

        let mut next_commit = PendingSessionSubmitCommit {
            dpb_initialized: self.session.dpb_initialized,
            session_reset_done: self.session.session_reset_done,
            quality_level_dirty: self.session.quality_level_dirty,
            rate_control_dirty: self.session.rate_control_dirty,
            gop_frame_idx: self.session.gop_frame_idx,
            idr_pic_id: self.session.idr_pic_id,
        };

        on_stage("vkResetFences(video)")?;
        unsafe {
            dev.reset_fences(&[self.encode_fence])
                .map_err(|result| VideoEncoderError::VkCall {
                    op: "vkResetFences(video)",
                    result,
                })?;
        }
        on_stage("vkResetCommandBuffer(video)")?;
        unsafe {
            dev.reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())
                .map_err(|result| VideoEncoderError::VkCall {
                    op: "vkResetCommandBuffer(video)",
                    result,
                })?;
        }
        on_stage("vkBeginCommandBuffer(video)")?;
        unsafe {
            dev.begin_command_buffer(
                self.command_buffer,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .map_err(|result| VideoEncoderError::VkCall {
                op: "vkBeginCommandBuffer(video)",
                result,
            })?;
            dev.cmd_reset_query_pool(self.command_buffer, self.session.query_pool, 0, 1);
        }

        // 1) 通过 Synchronization2 屏障完成输入图像队列族所有权转移与 DPB 初始化
        let mut init_barriers: Vec<vk::ImageMemoryBarrier2<'_>> = Vec::new();
        let compute_qf = self.ctx.graphics_compute_queue_family();
        if compute_qf != self.video_queue_family {
            let src_old_layout = if self.session.direct_storage_write {
                vk::ImageLayout::GENERAL
            } else {
                vk::ImageLayout::TRANSFER_DST_OPTIMAL
            };
            init_barriers.push(
                vk::ImageMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::NONE)
                    .src_access_mask(vk::AccessFlags2::NONE)
                    .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
                    .dst_access_mask(vk::AccessFlags2::VIDEO_ENCODE_READ_KHR)
                    .old_layout(src_old_layout)
                    .new_layout(vk::ImageLayout::VIDEO_ENCODE_SRC_KHR)
                    .src_queue_family_index(compute_qf)
                    .dst_queue_family_index(self.video_queue_family)
                    .image(self.session.src_image.image)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
            );
        }
        if !next_commit.dpb_initialized {
            for (img, layer_count) in self
                .session
                .dpb
                .all_images_for_init_barrier(self.session.dpb_slot_count)
            {
                init_barriers.push(
                    vk::ImageMemoryBarrier2::default()
                        .src_stage_mask(vk::PipelineStageFlags2::NONE)
                        .src_access_mask(vk::AccessFlags2::NONE)
                        .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
                        .dst_access_mask(
                            vk::AccessFlags2::VIDEO_ENCODE_READ_KHR
                                | vk::AccessFlags2::VIDEO_ENCODE_WRITE_KHR,
                        )
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::VIDEO_ENCODE_DPB_KHR)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(img)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count,
                        }),
                );
            }
            next_commit.dpb_initialized = true;
        }
        if !init_barriers.is_empty() {
            let dep_info = vk::DependencyInfo::default().image_memory_barriers(&init_barriers);
            unsafe {
                dev.cmd_pipeline_barrier2(self.command_buffer, &dep_info);
            }
        }

        // 2) 准备参考槽与重建槽描述
        let setup_res = self.session.dpb.picture_resource(
            setup_slot_idx,
            self.session.coded_width,
            self.session.coded_height,
        );
        let ref_res_opt = ref_slot_idx.map(|r_idx| {
            self.session.dpb.picture_resource(
                r_idx,
                self.session.coded_width,
                self.session.coded_height,
            )
        });

        let mut begin_slots: Vec<vk::VideoReferenceSlotInfoKHR<'_>> = Vec::with_capacity(2);
        if let (Some(r_idx), Some(r_res)) = (ref_slot_idx, ref_res_opt.as_ref()) {
            begin_slots.push(
                vk::VideoReferenceSlotInfoKHR::default()
                    .slot_index(r_idx as i32)
                    .picture_resource(r_res),
            );
        }
        // 新激活重建槽在 BeginVideoCoding 中传 slot_index = -1
        begin_slots.push(
            vk::VideoReferenceSlotInfoKHR::default()
                .slot_index(-1)
                .picture_resource(&setup_res),
        );

        let begin_coding = vk::VideoBeginCodingInfoKHR::default()
            .video_session(self.session.video_session)
            .video_session_parameters(self.session.session_params)
            .reference_slots(&begin_slots);
        unsafe {
            (self.vq_dev.fp().cmd_begin_video_coding_khr)(self.command_buffer, &begin_coding);
        }

        // 3) 首帧 RESET、quality_level = 0 与动态码率控制（仅按驱动实际支持能力配置）
        if !next_commit.session_reset_done
            || next_commit.quality_level_dirty
            || next_commit.rate_control_dirty
        {
            let mut ctrl_flags = vk::VideoCodingControlFlagsKHR::empty();
            if !next_commit.session_reset_done {
                ctrl_flags |= vk::VideoCodingControlFlagsKHR::RESET;
                next_commit.session_reset_done = true;
            }
            let apply_quality = next_commit
                .quality_level_dirty
                .then_some(self.session.active_quality_level)
                .flatten();
            next_commit.quality_level_dirty = false;
            if apply_quality.is_some() {
                ctrl_flags |= vk::VideoCodingControlFlagsKHR::ENCODE_QUALITY_LEVEL;
            }
            let mut ql_info = vk::VideoEncodeQualityLevelInfoKHR::default()
                .quality_level(apply_quality.unwrap_or(0));

            let rc_mode = self.session.supported_rc_mode;
            let use_rc = rc_mode != vk::VideoEncodeRateControlModeFlagsKHR::DISABLED
                && rc_mode != vk::VideoEncodeRateControlModeFlagsKHR::DEFAULT;

            if use_rc {
                ctrl_flags |= vk::VideoCodingControlFlagsKHR::ENCODE_RATE_CONTROL;
                next_commit.rate_control_dirty = false;
                let avg_bps = self.config.bitrate_bps;
                let max_bps = if rc_mode == vk::VideoEncodeRateControlModeFlagsKHR::CBR {
                    avg_bps
                } else {
                    avg_bps.saturating_mul(3) / 2
                };

                let mut h264_rc_layer = vk::VideoEncodeH264RateControlLayerInfoKHR::default();
                let mut h265_rc_layer = vk::VideoEncodeH265RateControlLayerInfoKHR::default();
                let mut layer = vk::VideoEncodeRateControlLayerInfoKHR::default()
                    .average_bitrate(avg_bps)
                    .max_bitrate(max_bps)
                    .frame_rate_numerator(self.config.fps)
                    .frame_rate_denominator(1);
                match self.config.codec {
                    VideoCodecProfile::H264 => {
                        layer = layer.push_next(&mut h264_rc_layer);
                    }
                    VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
                        layer = layer.push_next(&mut h265_rc_layer);
                    }
                }
                let layers = [layer];

                let h264_rc_flags = if self.config.gop_size > 0 {
                    vk::VideoEncodeH264RateControlFlagsKHR::REGULAR_GOP
                        | vk::VideoEncodeH264RateControlFlagsKHR::REFERENCE_PATTERN_FLAT
                } else {
                    vk::VideoEncodeH264RateControlFlagsKHR::REFERENCE_PATTERN_FLAT
                };
                let mut h264_rc = vk::VideoEncodeH264RateControlInfoKHR::default()
                    .flags(h264_rc_flags)
                    .gop_frame_count(self.config.gop_size)
                    .idr_period(self.config.gop_size)
                    .consecutive_b_frame_count(0)
                    .temporal_layer_count(1);
                let h265_rc_flags = if self.config.gop_size > 0 {
                    vk::VideoEncodeH265RateControlFlagsKHR::REGULAR_GOP
                        | vk::VideoEncodeH265RateControlFlagsKHR::REFERENCE_PATTERN_FLAT
                } else {
                    vk::VideoEncodeH265RateControlFlagsKHR::REFERENCE_PATTERN_FLAT
                };
                let mut h265_rc = vk::VideoEncodeH265RateControlInfoKHR::default()
                    .flags(h265_rc_flags)
                    .gop_frame_count(self.config.gop_size)
                    .idr_period(self.config.gop_size)
                    .consecutive_b_frame_count(0)
                    .sub_layer_count(1);

                let mut rc_info = vk::VideoEncodeRateControlInfoKHR::default()
                    .rate_control_mode(rc_mode)
                    .layers(&layers)
                    .virtual_buffer_size_in_ms(1000)
                    .initial_virtual_buffer_size_in_ms(500);
                let mut ctrl_info = vk::VideoCodingControlInfoKHR::default()
                    .flags(ctrl_flags)
                    .push_next(&mut rc_info);
                if apply_quality.is_some() {
                    ctrl_info = ctrl_info.push_next(&mut ql_info);
                }
                match self.config.codec {
                    VideoCodecProfile::H264 => {
                        ctrl_info = ctrl_info.push_next(&mut h264_rc);
                    }
                    VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
                        ctrl_info = ctrl_info.push_next(&mut h265_rc);
                    }
                }
                unsafe {
                    (self.vq_dev.fp().cmd_control_video_coding_khr)(
                        self.command_buffer,
                        &ctrl_info,
                    );
                }
            } else if !ctrl_flags.is_empty() {
                next_commit.rate_control_dirty = false;
                let mut ctrl_info = vk::VideoCodingControlInfoKHR::default().flags(ctrl_flags);
                if apply_quality.is_some() {
                    ctrl_info = ctrl_info.push_next(&mut ql_info);
                }
                unsafe {
                    (self.vq_dev.fp().cmd_control_video_coding_khr)(
                        self.command_buffer,
                        &ctrl_info,
                    );
                }
            } else {
                next_commit.rate_control_dirty = false;
            }
        }

        // 4) 记录单帧硬编命令（含 feedback query）
        let src_pic_res = vk::VideoPictureResourceInfoKHR::default()
            .coded_offset(vk::Offset2D { x: 0, y: 0 })
            .coded_extent(vk::Extent2D {
                width: self.session.coded_width,
                height: self.session.coded_height,
            })
            .base_array_layer(0)
            .image_view_binding(self.session.src_image.view);

        unsafe {
            dev.cmd_begin_query(
                self.command_buffer,
                self.session.query_pool,
                0,
                vk::QueryControlFlags::empty(),
            );
        }

        let (curr_frame_num, curr_poc) = if is_idr {
            next_commit.gop_frame_idx = 0;
            next_commit.idr_pic_id = next_commit.idr_pic_id.wrapping_add(1) & 0x7FFF;
            (0u32, 0i32)
        } else {
            match self.config.codec {
                VideoCodecProfile::H264 => {
                    let fn_num = next_commit.gop_frame_idx % H264_MAX_FRAME_NUM;
                    let poc = ((next_commit.gop_frame_idx as i32).wrapping_mul(2))
                        .rem_euclid(H264_MAX_POC_LSB);
                    (fn_num, poc)
                }
                VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
                    let poc = (next_commit.gop_frame_idx as i32).rem_euclid(H265_MAX_POC_LSB);
                    (next_commit.gop_frame_idx, poc)
                }
            }
        };

        let constant_qp =
            if self.session.supported_rc_mode == vk::VideoEncodeRateControlModeFlagsKHR::DISABLED {
                self.session.constant_qp
            } else {
                0
            };

        match self.config.codec {
            VideoCodecProfile::H264 => {
                record_h264_encode(
                    &self.ve_dev,
                    self.command_buffer,
                    self.session.bitstream_buffer,
                    self.session.bitstream_size,
                    src_pic_res,
                    &setup_res,
                    setup_slot_idx as i32,
                    ref_slot_idx.map(|idx| (idx as i32, ref_res_opt.as_ref().unwrap())),
                    is_idr,
                    next_commit.idr_pic_id,
                    curr_frame_num,
                    curr_poc,
                    self.session.last_ref_is_idr,
                    self.session.last_ref_frame_num,
                    self.session.last_ref_poc,
                    constant_qp,
                );
            }
            VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
                record_h265_encode(
                    &self.ve_dev,
                    self.command_buffer,
                    self.session.bitstream_buffer,
                    self.session.bitstream_size,
                    src_pic_res,
                    &setup_res,
                    setup_slot_idx as i32,
                    ref_slot_idx.map(|idx| (idx as i32, ref_res_opt.as_ref().unwrap())),
                    is_idr,
                    curr_poc,
                    self.session.last_ref_is_idr,
                    self.session.last_ref_poc,
                    constant_qp,
                );
            }
        }

        unsafe {
            dev.cmd_end_query(self.command_buffer, self.session.query_pool, 0);
            let end_coding = vk::VideoEndCodingInfoKHR::default();
            (self.vq_dev.fp().cmd_end_video_coding_khr)(self.command_buffer, &end_coding);
        }
        on_stage("vkEndCommandBuffer(video)")?;
        unsafe {
            dev.end_command_buffer(self.command_buffer)
                .map_err(|result| VideoEncoderError::VkCall {
                    op: "vkEndCommandBuffer(video)",
                    result,
                })?;
        }

        // 5) 提交到视频编码队列（通过 GPU 信号量直连等待 FramePreprocessPass 完成）
        let wait_sems = [self.preprocess_done_sem];
        let wait_stages = [vk::PipelineStageFlags::ALL_COMMANDS];
        let cbs = [self.command_buffer];
        let submit = [vk::SubmitInfo::default()
            .wait_semaphores(&wait_sems)
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(&cbs)];

        on_stage("vkQueueSubmit(video)")?;
        unsafe {
            self.ctx
                .submit_video_encode(&submit, self.encode_fence)
                .map_err(|result| VideoEncoderError::VkCall {
                    op: "vkQueueSubmit(video)",
                    result,
                })?;
        }

        Ok((
            InFlightVideoEncode {
                pts_ns,
                is_idr,
                setup_slot_idx,
                curr_frame_num,
                curr_poc,
            },
            next_commit,
        ))
    }

    /// 等待 [`Self::submit_prepared_frame`] 完成，使用 `VK_QUERY_RESULT_WAIT_BIT` 读取编码反馈并返回 Annex-B 码流。
    pub fn finish_submitted_frame(
        &mut self,
        in_flight: InFlightVideoEncode,
    ) -> Result<EncodedVideoPacket, VideoEncoderError> {
        let dev = self.ctx.device();
        unsafe {
            dev.wait_for_fences(&[self.encode_fence], true, 5_000_000_000)
                .map_err(|result| VideoEncoderError::VkCall {
                    op: "vkWaitForFences(video)",
                    result,
                })?;
        }
        self.encode_in_flight = false;

        // 使用 VK_QUERY_RESULT_WAIT_BIT 直接同步读取编码反馈，彻底消除 2ms 睡眠轮询。
        let mut feedback = [[0u32; 3]; 1];
        unsafe {
            dev.get_query_pool_results(
                self.session.query_pool,
                0,
                &mut feedback,
                vk::QueryResultFlags::WAIT | vk::QueryResultFlags::WITH_STATUS_KHR,
            )
        }
        .map_err(|result| VideoEncoderError::VkCall {
            op: "vkGetQueryPoolResults(video)",
            result,
        })?;

        let offset = u64::from(feedback[0][0]);
        let bytes_written = u64::from(feedback[0][1]);
        let status = i64::from(feedback[0][2] as i32);
        if status <= 0
            || bytes_written == 0
            || offset.saturating_add(bytes_written) > self.session.bitstream_size
        {
            return Err(VideoEncoderError::EncodeQueryIncomplete {
                status,
                offset,
                bytes_written,
            });
        }

        let mut annex_b_data = Vec::with_capacity(
            if in_flight.is_idr {
                self.session.header_annex_b.len()
            } else {
                0
            } + bytes_written as usize,
        );
        if in_flight.is_idr {
            annex_b_data.extend_from_slice(&self.session.header_annex_b);
        }

        unsafe {
            let mapped = dev
                .map_memory(
                    self.session.bitstream_memory,
                    offset,
                    bytes_written,
                    vk::MemoryMapFlags::empty(),
                )
                .map_err(|result| VideoEncoderError::VkCall {
                    op: "vkMapMemory(bitstream)",
                    result,
                })?;
            let slice = std::slice::from_raw_parts(mapped.cast::<u8>(), bytes_written as usize);
            annex_b_data.extend_from_slice(slice);
            dev.unmap_memory(self.session.bitstream_memory);
        }

        let frame_index = self.session.frame_index;
        self.session.frame_index = self.session.frame_index.saturating_add(1);
        self.session.gop_frame_idx = self.session.gop_frame_idx.saturating_add(1);
        self.session.last_ref_slot = Some(in_flight.setup_slot_idx);
        self.session.last_ref_is_idr = in_flight.is_idr;
        self.session.last_ref_frame_num = in_flight.curr_frame_num;
        self.session.last_ref_poc = in_flight.curr_poc;
        self.force_idr_next = false;

        Ok(EncodedVideoPacket {
            codec: self.config.codec,
            width: self.config.width,
            height: self.config.height,
            pts_ns: in_flight.pts_ns,
            frame_index,
            is_keyframe: in_flight.is_idr,
            annex_b_data,
        })
    }
}
