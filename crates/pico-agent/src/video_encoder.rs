//! 通用硬件视频编码抽象 `VideoEncoderBackend` 与 `VulkanVideoBackend` 跨厂商主后端。
//!
//! 严格跨显卡通用：所有队列族、编码 Profile、DPB 槽位布局、CTB/TB 块尺寸与码率控制模式均经
//! `VK_KHR_video_queue` / `VK_KHR_video_encode_queue` / `VK_KHR_video_encode_h264` / `VK_KHR_video_encode_h265`
//! 在运行时动态查询，零显卡型号硬编码。

use std::ptr;
use std::sync::Arc;

use ash::vk;
use pico_ipc::control::{VideoCodecCapability, VideoEncoderBackendKind};

use crate::gpu_vulkan::{GpuVulkanError, VulkanGpuContext};
use crate::preprocess::{PreprocessOutputFormat, VideoColorRange, VideoPlaneCopyTarget};

#[derive(Debug, thiserror::Error)]
pub enum VideoEncoderError {
    #[error("GPU context error: {0}")]
    Gpu(#[from] GpuVulkanError),

    #[error("Vulkan Video call failed ({op}): {result:?}")]
    VkCall {
        op: &'static str,
        result: vk::Result,
    },

    #[error("encoder configuration or hardware capability unsupported: {0}")]
    Unsupported(String),

    #[error(
        "encode query feedback anomaly: status={status} offset={offset} bytes_written={bytes_written}"
    )]
    EncodeQueryIncomplete {
        status: i64,
        offset: u64,
        bytes_written: u64,
    },
}

/// 硬件编码格式档位（决定色彩位深与输入像素格式 `NV12` / `P010`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VideoCodecProfile {
    /// H.264 / AVC 8-bit (`NV12`)
    H264,
    /// HEVC / H.265 Main 8-bit (`NV12`)
    Hevc8Bit,
    /// HEVC / H.265 Main 10 10-bit (`P010`)
    Hevc10Bit,
}

impl VideoCodecProfile {
    pub const fn required_input_format(self) -> PreprocessOutputFormat {
        match self {
            Self::H264 | Self::Hevc8Bit => PreprocessOutputFormat::Nv12,
            Self::Hevc10Bit => PreprocessOutputFormat::P010,
        }
    }

    pub const fn capability(self) -> VideoCodecCapability {
        match self {
            Self::H264 => VideoCodecCapability::H264,
            Self::Hevc8Bit => VideoCodecCapability::Hevc,
            Self::Hevc10Bit => VideoCodecCapability::Hevc10Bit,
        }
    }

    pub const fn is_10bit(self) -> bool {
        matches!(self, Self::Hevc10Bit)
    }
}

/// 硬件编码器会话配置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoEncoderConfig {
    pub codec: VideoCodecProfile,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u64,
    pub gop_size: u32,
    pub color_range: VideoColorRange,
}

impl VideoEncoderConfig {
    pub fn new(
        codec: VideoCodecProfile,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u64,
    ) -> Self {
        Self {
            codec,
            width: width.max(64) & !1,
            height: height.max(64) & !1,
            fps: fps.max(1),
            bitrate_bps: bitrate_bps.max(500_000),
            gop_size: fps.max(30),
            color_range: VideoColorRange::Limited,
        }
    }

    pub const fn with_color_range(mut self, color_range: VideoColorRange) -> Self {
        self.color_range = color_range;
        self
    }
}

/// 单帧硬件编码输出包（Annex-B 字节流，关键帧前置 VPS/SPS/PPS 头）。
#[derive(Clone, Debug)]
pub struct EncodedVideoPacket {
    pub codec: VideoCodecProfile,
    pub width: u32,
    pub height: u32,
    pub pts_ns: i64,
    pub frame_index: u64,
    pub is_keyframe: bool,
    pub annex_b_data: Vec<u8>,
}

/// 通用硬件视频编码器后端抽象：统一支持热打 IDR、动态调码率、动态重建输出分辨率。
pub trait VideoEncoderBackend: Send {
    fn backend_kind(&self) -> VideoEncoderBackendKind;
    fn config(&self) -> VideoEncoderConfig;
    /// 强制下一帧编码为 IDR 关键帧（热打 IDR）。
    fn request_idr(&mut self);
    /// 运行期动态调整目标平均/峰值码率（bps）。
    fn update_bitrate(&mut self, bitrate_bps: u64) -> Result<(), VideoEncoderError>;
    /// 运行期动态重建编码器输出分辨率与目标帧率（用于物理屏无损串流切分辨率、帧率切换等场景）。
    fn reconfigure(&mut self, width: u32, height: u32, fps: u32) -> Result<(), VideoEncoderError>;
    /// 返回供 `FramePreprocessPass` 写入的多平面视频源图像与同步信号量目标。
    fn prepare_input_target(&mut self) -> VideoPlaneCopyTarget;
    /// 编码已由 `FramePreprocessPass` 填充完毕的输入帧，返回标准 Annex-B 码流包。
    fn encode_prepared_frame(
        &mut self,
        pts_ns: i64,
    ) -> Result<EncodedVideoPacket, VideoEncoderError>;
}

// =============================================================================
// 跨厂商 Vulkan Video Encode 主后端（H.264 / HEVC 8-bit / HEVC 10-bit）
// =============================================================================

struct OwnedVkImage {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
}

impl OwnedVkImage {
    fn destroy(self, dev: &ash::Device) {
        unsafe {
            dev.destroy_image_view(self.view, None);
            dev.destroy_image(self.image, None);
            dev.free_memory(self.memory, None);
        }
    }
}

enum DpbStorage {
    Separate(Vec<OwnedVkImage>),
    Layered(OwnedVkImage),
}

impl DpbStorage {
    fn destroy(self, dev: &ash::Device) {
        match self {
            Self::Separate(imgs) => {
                for im in imgs {
                    im.destroy(dev);
                }
            }
            Self::Layered(im) => im.destroy(dev),
        }
    }

    fn picture_resource(
        &self,
        slot_idx: usize,
        coded_width: u32,
        coded_height: u32,
    ) -> vk::VideoPictureResourceInfoKHR<'static> {
        match self {
            Self::Separate(imgs) => vk::VideoPictureResourceInfoKHR::default()
                .coded_offset(vk::Offset2D { x: 0, y: 0 })
                .coded_extent(vk::Extent2D {
                    width: coded_width,
                    height: coded_height,
                })
                .base_array_layer(0)
                .image_view_binding(imgs[slot_idx].view),
            Self::Layered(img) => vk::VideoPictureResourceInfoKHR::default()
                .coded_offset(vk::Offset2D { x: 0, y: 0 })
                .coded_extent(vk::Extent2D {
                    width: coded_width,
                    height: coded_height,
                })
                .base_array_layer(slot_idx as u32)
                .image_view_binding(img.view),
        }
    }

    fn all_images_for_init_barrier(&self, slot_count: u32) -> Vec<(vk::Image, u32)> {
        match self {
            Self::Separate(imgs) => imgs.iter().map(|i| (i.image, 1)).collect(),
            Self::Layered(img) => vec![(img.image, slot_count)],
        }
    }
}

/// H.264 SPS `log2_max_frame_num_minus4`（8 -> `MaxFrameNum = 1 << 12 = 4096`）。
const H264_LOG2_MAX_FRAME_NUM_MINUS4: u8 = 8;
const H264_MAX_FRAME_NUM: u32 = 1u32 << (H264_LOG2_MAX_FRAME_NUM_MINUS4 + 4);
/// H.264 SPS `log2_max_pic_order_cnt_lsb_minus4`（8 -> `MaxPicOrderCntLsb = 1 << 12 = 4096`）。
const H264_LOG2_MAX_POC_LSB_MINUS4: u8 = 8;
const H264_MAX_POC_LSB: i32 = 1i32 << (H264_LOG2_MAX_POC_LSB_MINUS4 + 4);
/// HEVC SPS `log2_max_pic_order_cnt_lsb_minus4`（8 -> `MaxPicOrderCntLsb = 1 << 12 = 4096`）。
const H265_LOG2_MAX_POC_LSB_MINUS4: u8 = 8;
const H265_MAX_POC_LSB: i32 = 1i32 << (H265_LOG2_MAX_POC_LSB_MINUS4 + 4);

/// 已提交至视频编码队列、等待 `encode_fence` 与 feedback query 的在途帧上下文（支撑双目 VR 流水提交）。
#[derive(Clone, Copy, Debug)]
pub struct InFlightVideoEncode {
    pts_ns: i64,
    is_idr: bool,
    setup_slot_idx: usize,
    curr_frame_num: u32,
    curr_poc: i32,
}

#[derive(Clone, Copy)]
enum CodecParamCaps {
    H264 {
        max_level_idc: vk::native::StdVideoH264LevelIdc,
        std_syntax_flags: vk::VideoEncodeH264StdFlagsKHR,
        prefer_cabac: bool,
    },
    H265 {
        max_level_idc: vk::native::StdVideoH265LevelIdc,
        ctb_sizes: vk::VideoEncodeH265CtbSizeFlagsKHR,
        transform_block_sizes: vk::VideoEncodeH265TransformBlockSizeFlagsKHR,
        std_syntax_flags: vk::VideoEncodeH265StdFlagsKHR,
    },
}

/// 编码输入源图直写（`VIDEO_ENCODE_SRC_KHR | STORAGE`）的驱动能力探测记录。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectStorageProbeInfo {
    pub base_create_flags: vk::ImageCreateFlags,
    pub base_usage_flags: vk::ImageUsageFlags,
    pub probe_query_succeeded: bool,
    pub probed_image_type: Option<vk::ImageType>,
    pub probed_image_tiling: Option<vk::ImageTiling>,
    pub probed_create_flags: Option<vk::ImageCreateFlags>,
    pub probed_usage_flags: Option<vk::ImageUsageFlags>,
    pub selected_create_flags: Option<vk::ImageCreateFlags>,
    pub direct_storage_enabled: bool,
}

impl Default for DirectStorageProbeInfo {
    fn default() -> Self {
        Self {
            base_create_flags: vk::ImageCreateFlags::empty(),
            base_usage_flags: vk::ImageUsageFlags::empty(),
            probe_query_succeeded: false,
            probed_image_type: None,
            probed_image_tiling: None,
            probed_create_flags: None,
            probed_usage_flags: None,
            selected_create_flags: None,
            direct_storage_enabled: false,
        }
    }
}

/// 仅在 `vkQueueSubmit(video)` 返回 `Ok(())` 后才一次性写回 `VideoSessionResources` 的待提交状态快照。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingSessionSubmitCommit {
    dpb_initialized: bool,
    session_reset_done: bool,
    quality_level_dirty: bool,
    rate_control_dirty: bool,
    gop_frame_idx: u32,
    idr_pic_id: u16,
}

struct VideoSessionResources {
    coded_width: u32,
    coded_height: u32,
    dpb_slot_count: u32,
    max_active_refs: u32,
    active_tuning_mode: vk::VideoEncodeTuningModeKHR,
    active_quality_level: Option<u32>,
    direct_storage_write: bool,
    direct_storage_probe: DirectStorageProbeInfo,
    supported_rc_mode: vk::VideoEncodeRateControlModeFlagsKHR,
    constant_qp: i32,
    base_constant_qp: i32,
    initial_bitrate_bps: u64,
    min_qp: i32,
    max_qp: i32,
    param_caps: CodecParamCaps,
    video_session: vk::VideoSessionKHR,
    session_memories: Vec<vk::DeviceMemory>,
    session_params: vk::VideoSessionParametersKHR,
    header_annex_b: Vec<u8>,
    src_image: OwnedVkImage,
    direct_y_view: Option<vk::ImageView>,
    direct_uv_view: Option<vk::ImageView>,
    dpb: DpbStorage,
    bitstream_buffer: vk::Buffer,
    bitstream_memory: vk::DeviceMemory,
    bitstream_size: u64,
    query_pool: vk::QueryPool,
    dpb_initialized: bool,
    session_reset_done: bool,
    quality_level_dirty: bool,
    rate_control_dirty: bool,
    frame_index: u64,
    gop_frame_idx: u32,
    idr_pic_id: u16,
    last_ref_slot: Option<usize>,
    last_ref_is_idr: bool,
    last_ref_frame_num: u32,
    last_ref_poc: i32,
}

impl VideoSessionResources {
    fn apply_submit_commit(&mut self, commit: PendingSessionSubmitCommit) {
        self.dpb_initialized = commit.dpb_initialized;
        self.session_reset_done = commit.session_reset_done;
        self.quality_level_dirty = commit.quality_level_dirty;
        self.rate_control_dirty = commit.rate_control_dirty;
        self.gop_frame_idx = commit.gop_frame_idx;
        self.idr_pic_id = commit.idr_pic_id;
    }

    fn destroy(self, dev: &ash::Device, vq_dev: &ash::khr::video_queue::Device) {
        unsafe {
            dev.destroy_query_pool(self.query_pool, None);
            dev.destroy_buffer(self.bitstream_buffer, None);
            dev.free_memory(self.bitstream_memory, None);
            self.dpb.destroy(dev);
            if let Some(v) = self.direct_uv_view {
                dev.destroy_image_view(v, None);
            }
            if let Some(v) = self.direct_y_view {
                dev.destroy_image_view(v, None);
            }
            self.src_image.destroy(dev);
            (vq_dev.fp().destroy_video_session_parameters_khr)(
                dev.handle(),
                self.session_params,
                ptr::null(),
            );
            (vq_dev.fp().destroy_video_session_khr)(dev.handle(), self.video_session, ptr::null());
            for mem in self.session_memories {
                dev.free_memory(mem, None);
            }
        }
    }
}

/// 跨厂商 `VK_KHR_video_encode_queue` 主硬件编码后端（H.264 / HEVC 8-bit / HEVC 10-bit）。
pub struct VulkanVideoBackend {
    ctx: Arc<VulkanGpuContext>,
    config: VideoEncoderConfig,
    video_queue_family: u32,
    vq_inst: ash::khr::video_queue::Instance,
    ve_inst: ash::khr::video_encode_queue::Instance,
    vq_dev: ash::khr::video_queue::Device,
    ve_dev: ash::khr::video_encode_queue::Device,
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    preprocess_done_sem: vk::Semaphore,
    encode_fence: vk::Fence,
    encode_in_flight: bool,
    force_idr_next: bool,
    session: VideoSessionResources,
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

    /// 异步录制并提交一帧硬件视频编码命令（等待 `preprocess_done_sem`、完成后发 `encode_fence`），
    /// 不在 CPU 侧立即阻塞，供双目 VR 流水提交后调用 [`Self::finish_submitted_frame`] 回收码流。
    pub fn submit_prepared_frame(
        &mut self,
        pts_ns: i64,
    ) -> Result<InFlightVideoEncode, VideoEncoderError> {
        self.submit_prepared_frame_with_hook(pts_ns, |_| Ok(()))
    }

    fn submit_prepared_frame_with_hook(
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

// =============================================================================
// Vulkan Video 会话创建、能力查询与 SPS/PPS/VPS 导出实现
// =============================================================================

fn create_video_session_resources(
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

fn query_matching_video_format(
    vq_inst: &ash::khr::video_queue::Instance,
    phys: vk::PhysicalDevice,
    profile_list: &mut vk::VideoProfileListInfoKHR<'_>,
    usage: vk::ImageUsageFlags,
    expected: vk::Format,
) -> Result<vk::VideoFormatPropertiesKHR<'static>, VideoEncoderError> {
    let info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
        .image_usage(usage)
        .push_next(profile_list);
    let mut count = 0u32;
    let rc1 = unsafe {
        (vq_inst.fp().get_physical_device_video_format_properties_khr)(
            phys,
            &info,
            &raw mut count,
            ptr::null_mut(),
        )
    };
    if rc1 != vk::Result::SUCCESS || count == 0 {
        return Err(VideoEncoderError::Unsupported(format!(
            "physical device reported no supported video formats for usage {usage:?} (rc={rc1:?}, count={count})"
        )));
    }
    let mut props = vec![vk::VideoFormatPropertiesKHR::default(); count as usize];
    let rc2 = unsafe {
        (vq_inst.fp().get_physical_device_video_format_properties_khr)(
            phys,
            &info,
            &raw mut count,
            props.as_mut_ptr(),
        )
    };
    if rc2 != vk::Result::SUCCESS {
        return Err(VideoEncoderError::VkCall {
            op: "vkGetPhysicalDeviceVideoFormatPropertiesKHR",
            result: rc2,
        });
    }
    props
        .into_iter()
        .find(|p| p.format == expected)
        .ok_or_else(|| {
            VideoEncoderError::Unsupported(format!(
                "usage {usage:?} does not support required format {expected:?}"
            ))
        })
}

#[allow(clippy::too_many_arguments)]
fn create_codec_session_params(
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

#[allow(clippy::too_many_arguments)]
fn record_h264_encode(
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
fn record_h265_encode(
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirectStorageImagePlan {
    format: vk::Format,
    tiling: vk::ImageTiling,
    create_flags: vk::ImageCreateFlags,
    usage: vk::ImageUsageFlags,
}

/// 严格依据 `VUID-VkImageCreateInfo-pNext-06811` 检查驱动返回的 `VkVideoFormatPropertiesKHR`，
/// 决定是否允许创建 `VIDEO_ENCODE_SRC_KHR | STORAGE` 直写源图并构造仅含驱动声明支持位的创建标志。
fn resolve_direct_storage_image_plan(
    probed_result: Result<&vk::VideoFormatPropertiesKHR<'_>, &VideoEncoderError>,
) -> Option<DirectStorageImagePlan> {
    let probed_fmt = probed_result.ok()?;
    if probed_fmt.image_type != vk::ImageType::TYPE_2D {
        return None;
    }
    if !probed_fmt
        .image_usage_flags
        .contains(vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR)
    {
        return None;
    }
    if !probed_fmt
        .image_create_flags
        .contains(vk::ImageCreateFlags::MUTABLE_FORMAT)
    {
        return None;
    }
    let has_storage_usage = probed_fmt
        .image_usage_flags
        .contains(vk::ImageUsageFlags::STORAGE);
    let has_extended_usage = probed_fmt
        .image_create_flags
        .contains(vk::ImageCreateFlags::EXTENDED_USAGE);
    if !has_storage_usage && !has_extended_usage {
        return None;
    }

    let mut create_flags = vk::ImageCreateFlags::MUTABLE_FORMAT;
    if has_extended_usage {
        create_flags |= vk::ImageCreateFlags::EXTENDED_USAGE;
    }
    Some(DirectStorageImagePlan {
        format: probed_fmt.format,
        tiling: probed_fmt.image_tiling,
        create_flags,
        usage: vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::STORAGE,
    })
}

/// 动态探测并创建支持 `VIDEO_ENCODE_SRC_KHR | STORAGE` 直写零拷贝的多平面编码源图与
/// `PLANE_0` / `PLANE_1` 存储视图；任何驱动不支持环节均安全返回 `None` 并自动回退 staging 拷贝路径。
#[allow(clippy::too_many_arguments)]
fn try_create_direct_storage_src_image(
    ctx: &VulkanGpuContext,
    vq_inst: &ash::khr::video_queue::Instance,
    width: u32,
    height: u32,
    base_src_fmt: vk::VideoFormatPropertiesKHR<'static>,
    input_fmt: PreprocessOutputFormat,
    profiles: &[vk::VideoProfileInfoKHR<'_>],
) -> (
    Option<(OwnedVkImage, vk::ImageView, vk::ImageView)>,
    DirectStorageProbeInfo,
) {
    let inst = ctx.instance();
    let phys = ctx.physical_device();
    let dev = ctx.device();
    let y_fmt = input_fmt.y_plane_vk_format();
    let uv_fmt = input_fmt.uv_plane_vk_format();

    let mut probe_info = DirectStorageProbeInfo {
        base_create_flags: base_src_fmt.image_create_flags,
        base_usage_flags: base_src_fmt.image_usage_flags,
        ..DirectStorageProbeInfo::default()
    };

    let mut profile_list_probe = vk::VideoProfileListInfoKHR::default().profiles(profiles);
    let probed_res = query_matching_video_format(
        vq_inst,
        phys,
        &mut profile_list_probe,
        vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::STORAGE,
        base_src_fmt.format,
    );
    if let Ok(probed_fmt) = &probed_res {
        probe_info.probe_query_succeeded = true;
        probe_info.probed_image_type = Some(probed_fmt.image_type);
        probe_info.probed_image_tiling = Some(probed_fmt.image_tiling);
        probe_info.probed_create_flags = Some(probed_fmt.image_create_flags);
        probe_info.probed_usage_flags = Some(probed_fmt.image_usage_flags);
    }

    let Some(plan) = resolve_direct_storage_image_plan(probed_res.as_ref()) else {
        return (None, probe_info);
    };
    probe_info.selected_create_flags = Some(plan.create_flags);

    let y_props = unsafe { inst.get_physical_device_format_properties(phys, y_fmt) };
    let uv_props = unsafe { inst.get_physical_device_format_properties(phys, uv_fmt) };
    let (y_feats, uv_feats) = match plan.tiling {
        vk::ImageTiling::LINEAR => (
            y_props.linear_tiling_features,
            uv_props.linear_tiling_features,
        ),
        _ => (
            y_props.optimal_tiling_features,
            uv_props.optimal_tiling_features,
        ),
    };
    if !y_feats.contains(vk::FormatFeatureFlags::STORAGE_IMAGE)
        || !uv_feats.contains(vk::FormatFeatureFlags::STORAGE_IMAGE)
    {
        return (None, probe_info);
    }

    let mut profile_list_check = vk::VideoProfileListInfoKHR::default().profiles(profiles);
    let img_fmt_info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(plan.format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(plan.tiling)
        .usage(plan.usage)
        .flags(plan.create_flags)
        .push_next(&mut profile_list_check);
    let mut img_fmt_out = vk::ImageFormatProperties2::default();
    let support_rc = unsafe {
        inst.get_physical_device_image_format_properties2(phys, &img_fmt_info, &mut img_fmt_out)
    };
    if support_rc.is_err()
        || img_fmt_out.image_format_properties.max_extent.width < width
        || img_fmt_out.image_format_properties.max_extent.height < height
    {
        return (None, probe_info);
    }

    let mut profile_list = vk::VideoProfileListInfoKHR::default().profiles(profiles);
    let img_ci = vk::ImageCreateInfo::default()
        .flags(plan.create_flags)
        .image_type(vk::ImageType::TYPE_2D)
        .format(plan.format)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(plan.tiling)
        .usage(plan.usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut profile_list);

    let Ok(image) = (unsafe { dev.create_image(&img_ci, None) }) else {
        return (None, probe_info);
    };
    let reqs = unsafe { dev.get_image_memory_requirements(image) };
    let Some(mem_idx) = ctx
        .find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
        .or_else(|| {
            ctx.find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
        })
    else {
        unsafe {
            dev.destroy_image(image, None);
        }
        return (None, probe_info);
    };
    let ai = vk::MemoryAllocateInfo::default()
        .allocation_size(reqs.size)
        .memory_type_index(mem_idx);
    let memory = match unsafe { dev.allocate_memory(&ai, None) } {
        Ok(m) => m,
        Err(_) => {
            unsafe {
                dev.destroy_image(image, None);
            }
            return (None, probe_info);
        }
    };
    if unsafe { dev.bind_image_memory(image, memory, 0) }.is_err() {
        unsafe {
            dev.destroy_image(image, None);
            dev.free_memory(memory, None);
        }
        return (None, probe_info);
    }

    // 多平面编码源视图：显式限定 usage = VIDEO_ENCODE_SRC_KHR（符合 EXTENDED_USAGE 规范）
    let mut video_view_usage =
        vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR);
    let video_view_ci = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(plan.format)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        })
        .push_next(&mut video_view_usage);
    let video_view = match unsafe { dev.create_image_view(&video_view_ci, None) } {
        Ok(v) => v,
        Err(_) => {
            unsafe {
                dev.destroy_image(image, None);
                dev.free_memory(memory, None);
            }
            return (None, probe_info);
        }
    };

    // 单平面 Y / UV Compute 存储直写视图：显式限定 usage = STORAGE
    let mut storage_usage_y =
        vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::STORAGE);
    let y_view_ci = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(y_fmt)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::PLANE_0,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        })
        .push_next(&mut storage_usage_y);
    let y_view = match unsafe { dev.create_image_view(&y_view_ci, None) } {
        Ok(v) => v,
        Err(_) => {
            unsafe {
                dev.destroy_image_view(video_view, None);
                dev.destroy_image(image, None);
                dev.free_memory(memory, None);
            }
            return (None, probe_info);
        }
    };

    let mut storage_usage_uv =
        vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::STORAGE);
    let uv_view_ci = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(uv_fmt)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::PLANE_1,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        })
        .push_next(&mut storage_usage_uv);
    let uv_view = match unsafe { dev.create_image_view(&uv_view_ci, None) } {
        Ok(v) => v,
        Err(_) => {
            unsafe {
                dev.destroy_image_view(y_view, None);
                dev.destroy_image_view(video_view, None);
                dev.destroy_image(image, None);
                dev.free_memory(memory, None);
            }
            return (None, probe_info);
        }
    };

    probe_info.direct_storage_enabled = true;
    (
        Some((
            OwnedVkImage {
                image,
                memory,
                view: video_view,
            },
            y_view,
            uv_view,
        )),
        probe_info,
    )
}

#[allow(clippy::too_many_arguments)]
fn create_video_image(
    ctx: &VulkanGpuContext,
    width: u32,
    height: u32,
    array_layers: u32,
    format: vk::Format,
    flags: vk::ImageCreateFlags,
    tiling: vk::ImageTiling,
    usage: vk::ImageUsageFlags,
    profiles: &[vk::VideoProfileInfoKHR<'_>],
) -> Result<OwnedVkImage, VideoEncoderError> {
    let dev = ctx.device();
    let mut profile_list = vk::VideoProfileListInfoKHR::default().profiles(profiles);
    let img_ci = vk::ImageCreateInfo::default()
        .flags(flags)
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(array_layers)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(tiling)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut profile_list);

    let image =
        unsafe { dev.create_image(&img_ci, None) }.map_err(|result| VideoEncoderError::VkCall {
            op: "vkCreateImage(video)",
            result,
        })?;
    let reqs = unsafe { dev.get_image_memory_requirements(image) };
    let Some(mem_idx) = ctx
        .find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
        .or_else(|| {
            ctx.find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
        })
    else {
        unsafe {
            dev.destroy_image(image, None);
        }
        return Err(VideoEncoderError::Unsupported(
            "no compatible memory type found for video image".to_owned(),
        ));
    };
    let ai = vk::MemoryAllocateInfo::default()
        .allocation_size(reqs.size)
        .memory_type_index(mem_idx);
    let memory = match unsafe { dev.allocate_memory(&ai, None) } {
        Ok(m) => m,
        Err(result) => {
            unsafe {
                dev.destroy_image(image, None);
            }
            return Err(VideoEncoderError::VkCall {
                op: "vkAllocateMemory(video_image)",
                result,
            });
        }
    };
    if let Err(result) = unsafe { dev.bind_image_memory(image, memory, 0) } {
        unsafe {
            dev.destroy_image(image, None);
            dev.free_memory(memory, None);
        }
        return Err(VideoEncoderError::VkCall {
            op: "vkBindImageMemory(video_image)",
            result,
        });
    }

    let view_type = if array_layers > 1 {
        vk::ImageViewType::TYPE_2D_ARRAY
    } else {
        vk::ImageViewType::TYPE_2D
    };
    let view_ci = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(view_type)
        .format(format)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: array_layers,
        });
    let view = match unsafe { dev.create_image_view(&view_ci, None) } {
        Ok(v) => v,
        Err(result) => {
            unsafe {
                dev.destroy_image(image, None);
                dev.free_memory(memory, None);
            }
            return Err(VideoEncoderError::VkCall {
                op: "vkCreateImageView(video)",
                result,
            });
        }
    };
    Ok(OwnedVkImage {
        image,
        memory,
        view,
    })
}

fn create_bitstream_buffer(
    ctx: &VulkanGpuContext,
    size: u64,
    profiles: &[vk::VideoProfileInfoKHR<'_>],
) -> Result<(vk::Buffer, vk::DeviceMemory), VideoEncoderError> {
    let dev = ctx.device();
    let mut profile_list = vk::VideoProfileListInfoKHR::default().profiles(profiles);
    let buf_ci = vk::BufferCreateInfo::default()
        .size(size)
        .usage(vk::BufferUsageFlags::VIDEO_ENCODE_DST_KHR)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .push_next(&mut profile_list);
    let buf = unsafe { dev.create_buffer(&buf_ci, None) }.map_err(|result| {
        VideoEncoderError::VkCall {
            op: "vkCreateBuffer(bitstream)",
            result,
        }
    })?;
    let reqs = unsafe { dev.get_buffer_memory_requirements(buf) };
    let Some(mem_idx) = ctx
        .find_memory_type_index(
            reqs.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE
                | vk::MemoryPropertyFlags::HOST_COHERENT
                | vk::MemoryPropertyFlags::HOST_CACHED,
        )
        .or_else(|| {
            ctx.find_memory_type_index(
                reqs.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )
        })
    else {
        unsafe {
            dev.destroy_buffer(buf, None);
        }
        return Err(VideoEncoderError::Unsupported(
            "no HOST_VISIBLE memory type found for bitstream output".to_owned(),
        ));
    };
    let ai = vk::MemoryAllocateInfo::default()
        .allocation_size(reqs.size)
        .memory_type_index(mem_idx);
    let mem = match unsafe { dev.allocate_memory(&ai, None) } {
        Ok(m) => m,
        Err(result) => {
            unsafe {
                dev.destroy_buffer(buf, None);
            }
            return Err(VideoEncoderError::VkCall {
                op: "vkAllocateMemory(bitstream)",
                result,
            });
        }
    };
    if let Err(result) = unsafe { dev.bind_buffer_memory(buf, mem, 0) } {
        unsafe {
            dev.destroy_buffer(buf, None);
            dev.free_memory(mem, None);
        }
        return Err(VideoEncoderError::VkCall {
            op: "vkBindBufferMemory(bitstream)",
            result,
        });
    }
    Ok((buf, mem))
}

const fn align_up_u32(val: u32, align: u32) -> u32 {
    if align <= 1 {
        return val;
    }
    let rem = val % align;
    if rem == 0 { val } else { val + (align - rem) }
}

const fn align_up_u64(val: u64, align: u64) -> u64 {
    if align <= 1 {
        return val;
    }
    let rem = val % align;
    if rem == 0 { val } else { val + (align - rem) }
}

#[cfg(test)]
#[path = "../tests/common/bitstream_verifier.rs"]
pub(crate) mod bitstream_verifier;

#[cfg(test)]
mod tests {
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
            .image_create_flags(
                vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::DISJOINT,
            )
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
        let cfg =
            VideoEncoderConfig::new(VideoCodecProfile::Hevc8Bit, width, height, 60, 8_000_000)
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
}
