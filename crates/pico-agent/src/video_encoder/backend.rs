use std::ptr;
use std::sync::Arc;

use ash::vk;
use pico_ipc::control::VideoEncoderBackendKind;

use super::codec_params::create_codec_session_params;
use super::session::create_video_session_resources;
use super::types::{
    CodecParamCaps, DirectStorageProbeInfo, DpbStorage, EncodedVideoPacket, OwnedVkImage,
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VideoEncoderError,
    VideoSessionResources,
};
use crate::gpu_vulkan::{GpuVulkanError, VulkanGpuContext};
use crate::preprocess::{VideoColorRange, VideoPlaneCopyTarget};

/// 跨厂商 `VK_KHR_video_encode_queue` 主硬件编码后端（H.264 / HEVC 8-bit / HEVC 10-bit）。
pub struct VulkanVideoBackend {
    pub(super) ctx: Arc<VulkanGpuContext>,
    pub(super) config: VideoEncoderConfig,
    pub(super) video_queue_family: u32,
    pub(super) vq_inst: ash::khr::video_queue::Instance,
    pub(super) ve_inst: ash::khr::video_encode_queue::Instance,
    pub(super) vq_dev: ash::khr::video_queue::Device,
    pub(super) ve_dev: ash::khr::video_encode_queue::Device,
    pub(super) command_pool: vk::CommandPool,
    pub(super) command_buffer: vk::CommandBuffer,
    pub(super) preprocess_done_sem: vk::Semaphore,
    pub(super) encode_fence: vk::Fence,
    pub(super) encode_in_flight: bool,
    pub(super) force_idr_next: bool,
    pub(super) session: VideoSessionResources,
}

// SAFETY: `VulkanVideoBackend` 独占持有其 Vulkan Video 会话、命令池、缓冲与同步对象，按 `&mut self` 串行编码。
unsafe impl Send for VulkanVideoBackend {}

impl VulkanVideoBackend {
    pub fn new(
        ctx: Arc<VulkanGpuContext>,
        config: VideoEncoderConfig,
    ) -> Result<Self, VideoEncoderError> {
        match config.codec {
            VideoCodecProfile::H264 => {
                if !ctx.supports_vulkan_video_h264() {
                    return Err(VideoEncoderError::Unsupported(
                        "physical device does not support VK_KHR_video_encode_h264".to_owned(),
                    ));
                }
            }
            VideoCodecProfile::Hevc8Bit => {
                if !ctx.supports_vulkan_video_h265() {
                    return Err(VideoEncoderError::Unsupported(
                        "physical device does not support VK_KHR_video_encode_h265 (Main 8-bit NV12)"
                            .to_owned(),
                    ));
                }
            }
            VideoCodecProfile::Hevc10Bit => {
                if !ctx.supports_vulkan_video_h265_10bit() {
                    return Err(VideoEncoderError::Unsupported(
                        "physical device does not support VK_KHR_video_encode_h265 (Main10 10-bit P010)"
                            .to_owned(),
                    ));
                }
            }
        }

        let vqf = ctx.video_encode_queue_family().ok_or_else(|| {
            VideoEncoderError::Unsupported(
                "physical device exposes no VIDEO_ENCODE queue family".to_owned(),
            )
        })?;
        let _video_queue = ctx.video_encode_queue().ok_or_else(|| {
            VideoEncoderError::Unsupported("failed to obtain VIDEO_ENCODE queue handle".to_owned())
        })?;

        let entry = unsafe { ash::Entry::load() }
            .map_err(|e| VideoEncoderError::Gpu(GpuVulkanError::Loader(e.to_string())))?;
        let vq_inst = ash::khr::video_queue::Instance::new(&entry, ctx.instance());
        let ve_inst = ash::khr::video_encode_queue::Instance::new(&entry, ctx.instance());
        let vq_dev = ash::khr::video_queue::Device::new(ctx.instance(), ctx.device());
        let ve_dev = ash::khr::video_encode_queue::Device::new(ctx.instance(), ctx.device());

        let dev = ctx.device();
        let cp_ci = vk::CommandPoolCreateInfo::default()
            .queue_family_index(vqf.family_index)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let command_pool = unsafe { dev.create_command_pool(&cp_ci, None) }.map_err(|result| {
            VideoEncoderError::VkCall {
                op: "vkCreateCommandPool(video)",
                result,
            }
        })?;

        let cb_ai = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let command_buffer = match unsafe { dev.allocate_command_buffers(&cb_ai) } {
            Ok(cbs) => cbs[0],
            Err(result) => {
                unsafe {
                    dev.destroy_command_pool(command_pool, None);
                }
                return Err(VideoEncoderError::VkCall {
                    op: "vkAllocateCommandBuffers(video)",
                    result,
                });
            }
        };

        let preprocess_done_sem =
            match unsafe { dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) } {
                Ok(s) => s,
                Err(result) => {
                    unsafe {
                        dev.destroy_command_pool(command_pool, None);
                    }
                    return Err(VideoEncoderError::VkCall {
                        op: "vkCreateSemaphore(video)",
                        result,
                    });
                }
            };

        let encode_fence = match unsafe { dev.create_fence(&vk::FenceCreateInfo::default(), None) }
        {
            Ok(f) => f,
            Err(result) => {
                unsafe {
                    dev.destroy_semaphore(preprocess_done_sem, None);
                    dev.destroy_command_pool(command_pool, None);
                }
                return Err(VideoEncoderError::VkCall {
                    op: "vkCreateFence(video)",
                    result,
                });
            }
        };

        let session = match create_video_session_resources(
            &ctx,
            vqf.family_index,
            &vq_inst,
            &ve_inst,
            &vq_dev,
            &ve_dev,
            config,
        ) {
            Ok(s) => s,
            Err(err) => {
                unsafe {
                    dev.destroy_fence(encode_fence, None);
                    dev.destroy_semaphore(preprocess_done_sem, None);
                    dev.destroy_command_pool(command_pool, None);
                }
                return Err(err);
            }
        };

        Ok(Self {
            ctx,
            config,
            video_queue_family: vqf.family_index,
            vq_inst,
            ve_inst,
            vq_dev,
            ve_dev,
            command_pool,
            command_buffer,
            preprocess_done_sem,
            encode_fence,
            encode_in_flight: false,
            force_idr_next: true,
            session,
        })
    }

    pub fn header_annex_b(&self) -> &[u8] {
        &self.session.header_annex_b
    }

    pub const fn coded_extent(&self) -> (u32, u32) {
        (self.session.coded_width, self.session.coded_height)
    }

    pub const fn active_rate_control_mode(&self) -> vk::VideoEncodeRateControlModeFlagsKHR {
        self.session.supported_rc_mode
    }

    pub const fn active_tuning_mode(&self) -> vk::VideoEncodeTuningModeKHR {
        self.session.active_tuning_mode
    }

    pub const fn active_quality_level(&self) -> Option<u32> {
        self.session.active_quality_level
    }

    pub const fn direct_storage_write_enabled(&self) -> bool {
        self.session.direct_storage_write
    }

    pub const fn direct_storage_probe_info(&self) -> DirectStorageProbeInfo {
        self.session.direct_storage_probe
    }

    pub const fn is_encode_in_flight(&self) -> bool {
        self.encode_in_flight
    }

    #[cfg(test)]
    pub(crate) const fn is_force_idr_pending(&self) -> bool {
        self.force_idr_next
    }

    pub const fn color_range(&self) -> VideoColorRange {
        self.config.color_range
    }
}

/// 计算仅支持定 QP 的 Vulkan Video 驱动在 ABR 目标码率变更时的目标 QP：
/// 保证上下界满足 `lo <= hi` 且结果严格位于驱动声明的 `[min_qp, max_qp]` 范围内。
pub fn compute_constant_qp_for_bitrate(
    base_constant_qp: i32,
    initial_bitrate_bps: u64,
    target_bitrate_bps: u64,
    min_qp: i32,
    max_qp: i32,
) -> i32 {
    let cap_lo = min_qp.min(max_qp);
    let cap_hi = min_qp.max(max_qp);
    let ref_bps = initial_bitrate_bps.max(500_000) as f64;
    let clamped_bps = target_bitrate_bps.max(500_000) as f64;
    // H.264/HEVC 经验率失真关系：码率每减半约 +6 QP，保证仅支持定 QP 驱动下也能平滑响应 ABR。
    let delta_qp = (-6.0 * (clamped_bps / ref_bps).log2()).round() as i32;
    let lo = cap_lo.max(16).min(cap_hi);
    let hi = cap_hi.min(46).max(lo);
    base_constant_qp.saturating_add(delta_qp).clamp(lo, hi)
}

impl VideoEncoderBackend for VulkanVideoBackend {
    fn backend_kind(&self) -> VideoEncoderBackendKind {
        VideoEncoderBackendKind::VulkanVideo
    }

    fn config(&self) -> VideoEncoderConfig {
        self.config
    }

    fn request_idr(&mut self) {
        self.force_idr_next = true;
    }

    fn update_bitrate(&mut self, bitrate_bps: u64) -> Result<(), VideoEncoderError> {
        let clamped = bitrate_bps.max(500_000);
        self.config.bitrate_bps = clamped;
        if self.session.supported_rc_mode == vk::VideoEncodeRateControlModeFlagsKHR::DISABLED {
            self.session.constant_qp = compute_constant_qp_for_bitrate(
                self.session.base_constant_qp,
                self.session.initial_bitrate_bps,
                clamped,
                self.session.min_qp,
                self.session.max_qp,
            );
        } else {
            self.session.rate_control_dirty = true;
        }
        Ok(())
    }

    fn reconfigure(&mut self, width: u32, height: u32, fps: u32) -> Result<(), VideoEncoderError> {
        let new_w = width.max(64) & !1;
        let new_h = height.max(64) & !1;
        let new_fps = fps.max(1);
        let size_changed = new_w != self.config.width || new_h != self.config.height;
        let fps_changed = new_fps != self.config.fps;
        if !size_changed && !fps_changed {
            return Ok(());
        }
        let mut new_cfg = self.config;
        new_cfg.width = new_w;
        new_cfg.height = new_h;
        new_cfg.fps = new_fps;

        let dev = self.ctx.device();
        self.ctx.wait_video_encode_idle();
        self.encode_in_flight = false;

        if size_changed {
            let new_session = create_video_session_resources(
                &self.ctx,
                self.video_queue_family,
                &self.vq_inst,
                &self.ve_inst,
                &self.vq_dev,
                &self.ve_dev,
                new_cfg,
            )?;
            let old = std::mem::replace(&mut self.session, new_session);
            old.destroy(dev, &self.vq_dev);
            self.config = new_cfg;
            self.force_idr_next = true;
            return Ok(());
        }

        // 仅帧率变化（分辨率未变）：保留既有 VideoSession/DPB，仅热刷新 SPS/VUI 时序参数与码控帧率
        let (new_params, new_header) = create_codec_session_params(
            dev,
            &self.vq_dev,
            &self.ve_dev,
            self.session.video_session,
            new_cfg,
            self.session.coded_width,
            self.session.coded_height,
            self.session.param_caps,
            self.session.active_quality_level,
        )?;
        let old_params = std::mem::replace(&mut self.session.session_params, new_params);
        unsafe {
            (self.vq_dev.fp().destroy_video_session_parameters_khr)(
                dev.handle(),
                old_params,
                ptr::null(),
            );
        }
        self.session.header_annex_b = new_header;
        self.session.rate_control_dirty = true;
        self.config = new_cfg;
        // 补发携带最新 SPS/VUI time_scale 的 IDR 参数集，使解码端平滑切换帧率且不中断外层帧序号
        self.force_idr_next = true;
        Ok(())
    }

    fn prepare_input_target(&mut self) -> VideoPlaneCopyTarget {
        VideoPlaneCopyTarget {
            multiplanar_image: self.session.src_image.image,
            direct_y_view: self.session.direct_y_view,
            direct_uv_view: self.session.direct_uv_view,
            target_queue_family: self.video_queue_family,
            signal_semaphore: Some(self.preprocess_done_sem),
        }
    }

    fn encode_prepared_frame(
        &mut self,
        pts_ns: i64,
    ) -> Result<EncodedVideoPacket, VideoEncoderError> {
        let in_flight = self.submit_prepared_frame(pts_ns)?;
        self.finish_submitted_frame(in_flight)
    }
}

impl Drop for VulkanVideoBackend {
    fn drop(&mut self) {
        let dev = self.ctx.device();
        self.ctx.wait_video_encode_idle();
        self.encode_in_flight = false;
        // 取出空壳替换后再销毁旧会话资源
        let dummy_session = VideoSessionResources {
            coded_width: 0,
            coded_height: 0,
            dpb_slot_count: 0,
            max_active_refs: 0,
            active_tuning_mode: vk::VideoEncodeTuningModeKHR::DEFAULT,
            active_quality_level: None,
            direct_storage_write: false,
            direct_storage_probe: DirectStorageProbeInfo::default(),
            supported_rc_mode: vk::VideoEncodeRateControlModeFlagsKHR::DISABLED,
            constant_qp: 26,
            base_constant_qp: 26,
            initial_bitrate_bps: 500_000,
            min_qp: 0,
            max_qp: 51,
            param_caps: CodecParamCaps::H264 {
                max_level_idc: vk::native::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_5_1,
                std_syntax_flags: vk::VideoEncodeH264StdFlagsKHR::empty(),
                prefer_cabac: true,
            },
            video_session: vk::VideoSessionKHR::null(),
            session_memories: Vec::new(),
            session_params: vk::VideoSessionParametersKHR::null(),
            header_annex_b: Vec::new(),
            src_image: OwnedVkImage {
                image: vk::Image::null(),
                memory: vk::DeviceMemory::null(),
                view: vk::ImageView::null(),
            },
            direct_y_view: None,
            direct_uv_view: None,
            dpb: DpbStorage::Separate(Vec::new()),
            bitstream_buffer: vk::Buffer::null(),
            bitstream_memory: vk::DeviceMemory::null(),
            bitstream_size: 0,
            query_pool: vk::QueryPool::null(),
            dpb_initialized: false,
            session_reset_done: false,
            quality_level_dirty: false,
            rate_control_dirty: false,
            frame_index: 0,
            gop_frame_idx: 0,
            idr_pic_id: 0,
            last_ref_slot: None,
            last_ref_is_idr: false,
            last_ref_frame_num: 0,
            last_ref_poc: 0,
        };
        let old = std::mem::replace(&mut self.session, dummy_session);
        old.destroy(dev, &self.vq_dev);
        unsafe {
            dev.destroy_fence(self.encode_fence, None);
            dev.destroy_semaphore(self.preprocess_done_sem, None);
            dev.destroy_command_pool(self.command_pool, None);
        }
    }
}
