use std::ptr;

use ash::vk;
use pico_ipc::control::{VideoCodecCapability, VideoEncoderBackendKind};

use crate::gpu_vulkan::GpuVulkanError;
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

pub(super) struct OwnedVkImage {
    pub(super) image: vk::Image,
    pub(super) memory: vk::DeviceMemory,
    pub(super) view: vk::ImageView,
}

impl OwnedVkImage {
    pub(super) fn destroy(self, dev: &ash::Device) {
        unsafe {
            dev.destroy_image_view(self.view, None);
            dev.destroy_image(self.image, None);
            dev.free_memory(self.memory, None);
        }
    }
}

pub(super) enum DpbStorage {
    Separate(Vec<OwnedVkImage>),
    Layered(OwnedVkImage),
}

impl DpbStorage {
    pub(super) fn destroy(self, dev: &ash::Device) {
        match self {
            Self::Separate(imgs) => {
                for im in imgs {
                    im.destroy(dev);
                }
            }
            Self::Layered(im) => im.destroy(dev),
        }
    }

    pub(super) fn picture_resource(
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

    pub(super) fn all_images_for_init_barrier(&self, slot_count: u32) -> Vec<(vk::Image, u32)> {
        match self {
            Self::Separate(imgs) => imgs.iter().map(|i| (i.image, 1)).collect(),
            Self::Layered(img) => vec![(img.image, slot_count)],
        }
    }
}

/// H.264 SPS `log2_max_frame_num_minus4`（8 -> `MaxFrameNum = 1 << 12 = 4096`）。
pub(super) const H264_LOG2_MAX_FRAME_NUM_MINUS4: u8 = 8;
pub(super) const H264_MAX_FRAME_NUM: u32 = 1u32 << (H264_LOG2_MAX_FRAME_NUM_MINUS4 + 4);
/// H.264 SPS `log2_max_pic_order_cnt_lsb_minus4`（8 -> `MaxPicOrderCntLsb = 1 << 12 = 4096`）。
pub(super) const H264_LOG2_MAX_POC_LSB_MINUS4: u8 = 8;
pub(super) const H264_MAX_POC_LSB: i32 = 1i32 << (H264_LOG2_MAX_POC_LSB_MINUS4 + 4);
/// HEVC SPS `log2_max_pic_order_cnt_lsb_minus4`（8 -> `MaxPicOrderCntLsb = 1 << 12 = 4096`）。
pub(super) const H265_LOG2_MAX_POC_LSB_MINUS4: u8 = 8;
pub(super) const H265_MAX_POC_LSB: i32 = 1i32 << (H265_LOG2_MAX_POC_LSB_MINUS4 + 4);

/// 已提交至视频编码队列、等待 `encode_fence` 与 feedback query 的在途帧上下文（支撑双目 VR 流水提交）。
#[derive(Clone, Copy, Debug)]
pub struct InFlightVideoEncode {
    pub(super) pts_ns: i64,
    pub(super) is_idr: bool,
    pub(super) setup_slot_idx: usize,
    pub(super) curr_frame_num: u32,
    pub(super) curr_poc: i32,
}

#[derive(Clone, Copy)]
pub(super) enum CodecParamCaps {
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
pub(super) struct PendingSessionSubmitCommit {
    pub(super) dpb_initialized: bool,
    pub(super) session_reset_done: bool,
    pub(super) quality_level_dirty: bool,
    pub(super) rate_control_dirty: bool,
    pub(super) gop_frame_idx: u32,
    pub(super) idr_pic_id: u16,
}

pub(super) struct VideoSessionResources {
    pub(super) coded_width: u32,
    pub(super) coded_height: u32,
    pub(super) dpb_slot_count: u32,
    pub(super) max_active_refs: u32,
    pub(super) active_tuning_mode: vk::VideoEncodeTuningModeKHR,
    pub(super) active_quality_level: Option<u32>,
    pub(super) direct_storage_write: bool,
    pub(super) direct_storage_probe: DirectStorageProbeInfo,
    pub(super) supported_rc_mode: vk::VideoEncodeRateControlModeFlagsKHR,
    pub(super) constant_qp: i32,
    pub(super) base_constant_qp: i32,
    pub(super) initial_bitrate_bps: u64,
    pub(super) min_qp: i32,
    pub(super) max_qp: i32,
    pub(super) param_caps: CodecParamCaps,
    pub(super) video_session: vk::VideoSessionKHR,
    pub(super) session_memories: Vec<vk::DeviceMemory>,
    pub(super) session_params: vk::VideoSessionParametersKHR,
    pub(super) header_annex_b: Vec<u8>,
    pub(super) src_image: OwnedVkImage,
    pub(super) direct_y_view: Option<vk::ImageView>,
    pub(super) direct_uv_view: Option<vk::ImageView>,
    pub(super) dpb: DpbStorage,
    pub(super) bitstream_buffer: vk::Buffer,
    pub(super) bitstream_memory: vk::DeviceMemory,
    pub(super) bitstream_size: u64,
    pub(super) query_pool: vk::QueryPool,
    pub(super) dpb_initialized: bool,
    pub(super) session_reset_done: bool,
    pub(super) quality_level_dirty: bool,
    pub(super) rate_control_dirty: bool,
    pub(super) frame_index: u64,
    pub(super) gop_frame_idx: u32,
    pub(super) idr_pic_id: u16,
    pub(super) last_ref_slot: Option<usize>,
    pub(super) last_ref_is_idr: bool,
    pub(super) last_ref_frame_num: u32,
    pub(super) last_ref_poc: i32,
}

impl VideoSessionResources {
    pub(super) fn apply_submit_commit(&mut self, commit: PendingSessionSubmitCommit) {
        self.dpb_initialized = commit.dpb_initialized;
        self.session_reset_done = commit.session_reset_done;
        self.quality_level_dirty = commit.quality_level_dirty;
        self.rate_control_dirty = commit.rate_control_dirty;
        self.gop_frame_idx = commit.gop_frame_idx;
        self.idr_pic_id = commit.idr_pic_id;
    }

    pub(super) fn destroy(self, dev: &ash::Device, vq_dev: &ash::khr::video_queue::Device) {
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

pub(super) const fn align_up_u32(val: u32, align: u32) -> u32 {
    if align <= 1 {
        return val;
    }
    let rem = val % align;
    if rem == 0 { val } else { val + (align - rem) }
}

pub(super) const fn align_up_u64(val: u64, align: u64) -> u64 {
    if align <= 1 {
        return val;
    }
    let rem = val % align;
    if rem == 0 { val } else { val + (align - rem) }
}
