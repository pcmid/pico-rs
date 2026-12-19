use std::sync::Arc;

use ash::vk;

use crate::gpu_vulkan::{GpuVulkanError, VulkanGpuContext};

#[derive(Debug, thiserror::Error)]
pub enum PreprocessError {
    #[error("GPU context error: {0}")]
    Gpu(#[from] GpuVulkanError),

    #[error("Vulkan Compute call failed ({op}): {result:?}")]
    VkCall {
        op: &'static str,
        result: vk::Result,
    },

    #[error("invalid preprocess argument: {0}")]
    InvalidParam(String),
}

/// 预处理目标编码像素格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PreprocessOutputFormat {
    /// 8-bit 4:2:0 半平面（Y: R8_UNORM，UV: R8G8_UNORM），对应 `VK_FORMAT_G8_B8R8_2PLANE_420_UNORM`。
    Nv12,
    /// 10-bit 高位对齐 4:2:0 半平面（Y: R16_UNORM，UV: R16G16_UNORM），对应 `VK_FORMAT_G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16`。
    P010,
}

impl PreprocessOutputFormat {
    pub const fn y_plane_vk_format(self) -> vk::Format {
        match self {
            Self::Nv12 => vk::Format::R8_UNORM,
            Self::P010 => vk::Format::R16_UNORM,
        }
    }

    pub const fn uv_plane_vk_format(self) -> vk::Format {
        match self {
            Self::Nv12 => vk::Format::R8G8_UNORM,
            Self::P010 => vk::Format::R16G16_UNORM,
        }
    }

    pub const fn multiplanar_vk_format(self) -> vk::Format {
        match self {
            Self::Nv12 => vk::Format::G8_B8R8_2PLANE_420_UNORM,
            Self::P010 => vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16,
        }
    }

    pub const fn bytes_per_y_sample(self) -> usize {
        match self {
            Self::Nv12 => 1,
            Self::P010 => 2,
        }
    }

    pub const fn bytes_per_uv_pair(self) -> usize {
        match self {
            Self::Nv12 => 2,
            Self::P010 => 4,
        }
    }
}

/// 归一化源纹理采样矩形 `(u0, v0, du, dv)`。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreprocessSourceRect {
    pub u0: f32,
    pub v0: f32,
    pub du: f32,
    pub dv: f32,
}

impl PreprocessSourceRect {
    pub const FULL: Self = Self {
        u0: 0.0,
        v0: 0.0,
        du: 1.0,
        dv: 1.0,
    };

    pub fn from_pixels(x: i32, y: i32, w: u32, h: u32, tex_w: u32, tex_h: u32) -> Self {
        let tw = tex_w.max(1) as f32;
        let th = tex_h.max(1) as f32;
        Self {
            u0: (x.max(0) as f32) / tw,
            v0: (y.max(0) as f32) / th,
            du: (w.max(1) as f32) / tw,
            dv: (h.max(1) as f32) / th,
        }
    }
}

/// 预处理与视频编码色彩范围（对应 VUI `video_full_range_flag`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VideoColorRange {
    /// BT.709 Limited Range（TV 范围：8-bit Y=[16,235] UV=[16,240]，10-bit Y=[64,940] UV=[64,960]）。
    #[default]
    Limited,
    /// BT.709 Full Range（PC 范围：8-bit Y/UV=[0,255]，10-bit Y/UV=[0,1023]，桌面串流与官方对齐）。
    Full,
}

/// 预处理几何映射模式。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum PreprocessWarpConfig {
    /// 常规线性缩放（桌面串流或 VR 线性直通模式）。
    #[default]
    Linear,
    /// VR 单眼 ET-AADT `31x31` 网格正向非线性预压缩（与头显反展开网格严格互逆）。
    EtAadt {
        /// 第一级 `u` 空间归一化注视中心 `(g_u, g_v)`（内部限幅在 `[0.1875, 0.8125]`）。
        center_uv: [f32; 2],
        /// 源逻辑渲染宽度 `>= 3000` 时为 `true`（`5/12` 高分档斜率），否则为 `false`（`1/2` 标准档斜率）。
        large_size: bool,
        /// 源纹理完整像素尺寸 `(tex_w, tex_h)`，用于按当前单眼矩形构建多级 Mipmap Bridge Texture 供单次 `textureLod` 三线性采样；
        /// 传入 `None` 时自动退回直接采样源图 mip 0。
        src_extent: Option<(u32, u32)>,
    },
}

/// 单路源纹理视图描述。
#[derive(Clone, Copy, Debug)]
pub struct PreprocessTextureViewDesc {
    pub image: vk::Image,
    /// 可选的已缓存 2D 图像视图（提供时免除每帧 `vkCreateImageView` / `vkDestroyImageView` 开销）。
    pub cached_view: Option<vk::ImageView>,
    pub format: vk::Format,
    pub array_layer: u32,
    pub src_rect: PreprocessSourceRect,
    pub current_layout: vk::ImageLayout,
}

/// 预处理输入源描述（单画面桌面/单眼 或 双目 SBS 左右拼接）。
#[derive(Clone, Copy, Debug)]
pub enum PreprocessInputSource {
    Single {
        source: PreprocessTextureViewDesc,
        swap_rb: bool,
        flip_y: bool,
    },
    StereoSbs {
        left: PreprocessTextureViewDesc,
        right: PreprocessTextureViewDesc,
        swap_rb: bool,
        flip_y: bool,
    },
}

/// 将单次 Compute Dispatch 产出的 Y / UV 平面直接写入或拷入下游硬件视频编码器多平面源图像的目标描述。
#[derive(Clone, Copy, Debug)]
pub struct VideoPlaneCopyTarget {
    pub multiplanar_image: vk::Image,
    /// 当驱动支持 `VIDEO_ENCODE_SRC_KHR | STORAGE` 直写时提供 `PLANE_0` 存储视图，省掉整图显存拷贝。
    pub direct_y_view: Option<vk::ImageView>,
    /// 当驱动支持 `VIDEO_ENCODE_SRC_KHR | STORAGE` 直写时提供 `PLANE_1` 存储视图，省掉整图显存拷贝。
    pub direct_uv_view: Option<vk::ImageView>,
    pub target_queue_family: u32,
    pub signal_semaphore: Option<vk::Semaphore>,
}

/// 异步 Compute 预处理提交持有的临时同步与视图资源句柄。
///
/// 下游编码 `encode_fence` 完成后调用 [`Self::mark_gpu_completed`] 再释放即可零等待销毁临时对象；
/// 若未完成即提前丢弃（如编码提交前报错），`Drop` 会等待计算队列空闲防止悬垂释放。
pub struct PendingPreprocessSubmit {
    pub(super) ctx: Arc<VulkanGpuContext>,
    pub(super) temp_view0: Option<vk::ImageView>,
    pub(super) temp_view1: Option<vk::ImageView>,
    pub(super) wait_sem: Option<vk::Semaphore>,
    pub(super) gpu_completed: bool,
}

impl PendingPreprocessSubmit {
    pub fn mark_gpu_completed(&mut self) {
        self.gpu_completed = true;
    }
}

impl Drop for PendingPreprocessSubmit {
    fn drop(&mut self) {
        if !self.gpu_completed {
            self.ctx.wait_graphics_compute_idle();
        }
        let dev = self.ctx.device();
        unsafe {
            if let Some(sem) = self.wait_sem.take() {
                dev.destroy_semaphore(sem, None);
            }
            if let Some(v1) = self.temp_view1.take() {
                dev.destroy_image_view(v1, None);
            }
            if let Some(v0) = self.temp_view0.take() {
                dev.destroy_image_view(v0, None);
            }
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct PreprocessPushConstants {
    pub(super) src0_rect: [f32; 4],
    pub(super) src1_rect: [f32; 4],
    pub(super) dst_width: u32,
    pub(super) dst_height: u32,
    pub(super) mode: u32,
    pub(super) flags: u32,
    pub(super) coded_width: u32,
    pub(super) coded_height: u32,
    pub(super) warp_u: f32,
    pub(super) warp_v: f32,
}

const _: () = assert!(std::mem::size_of::<PreprocessPushConstants>() == 64);

pub(super) struct PlaneImage {
    pub(super) image: vk::Image,
    pub(super) memory: vk::DeviceMemory,
    pub(super) view: vk::ImageView,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl PlaneImage {
    pub(super) fn destroy(self, dev: &ash::Device) {
        unsafe {
            dev.destroy_image_view(self.view, None);
            dev.destroy_image(self.image, None);
            dev.free_memory(self.memory, None);
        }
    }
}

/// ET-AADT 单眼硬件 Mipmap 桥接纹理（按单眼 `src_rect` 裁剪生成 mip 0..N，消除外围 16 点软采样及 SBS 接缝串色）。
pub(super) struct MipBridgeTexture {
    pub(super) image: vk::Image,
    pub(super) memory: vk::DeviceMemory,
    pub(super) view: vk::ImageView,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) mip_levels: u32,
    pub(super) format: vk::Format,
}

impl MipBridgeTexture {
    pub(super) fn destroy(self, dev: &ash::Device) {
        unsafe {
            dev.destroy_image_view(self.view, None);
            dev.destroy_image(self.image, None);
            dev.free_memory(self.memory, None);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct MipBridgePlan {
    pub(super) image: vk::Image,
    pub(super) view: vk::ImageView,
    pub(super) src_rect_px: [i32; 4],
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) mip_levels: u32,
}

/// 从 CPU 内存上传至 GPU 的暂存纹理（供 `wl_shm` 与 PipeWire `SPA_DATA_MemFd` 兜底路径使用）。
pub struct UploadedCpuImage {
    pub(super) ctx: Arc<VulkanGpuContext>,
    pub image: vk::Image,
    pub(super) memory: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub width: u32,
    pub height: u32,
    pub format: vk::Format,
}

impl Drop for UploadedCpuImage {
    fn drop(&mut self) {
        unsafe {
            self.ctx.device().destroy_image_view(self.view, None);
            self.ctx.device().destroy_image(self.image, None);
            self.ctx.device().free_memory(self.memory, None);
        }
    }
}
