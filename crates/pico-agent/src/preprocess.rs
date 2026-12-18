//! 统一 GPU 预处理管线 `FramePreprocessPass`（单一 Vulkan Compute Dispatch）。
//!
//! - 运行时直接加载由本机 `glslc` 编译并经 `spirv-val` 校验的 SPIR-V 字节码（零运行时着色器编译 crate）；
//! - 支持接入 OpenXR 投影层（GPU 侧先经 `VK_KHR_external_semaphore_fd` 导入并等待客户端 `SYNC_FD` 再读源图）
//!   与桌面采集帧（DMA-BUF 零拷贝或内存上传兜底）；
//! - 单次 Compute Dispatch 同时完成裁剪 / 双目 SBS 拼接、双线性缩放与 RGBA/BGRA -> BT.709 NV12 / P010 色彩转换；
//! - 支持热更新目标输出分辨率与像素格式（支撑物理屏无损串流切分辨率，绝不触碰宿主物理显示输出）。

use std::os::unix::io::OwnedFd;
use std::sync::Arc;

use ash::vk;

use crate::gpu_vulkan::{GpuVulkanError, VulkanGpuContext};

const SHADER_NV12_SPV: &[u8] = include_bytes!("shaders/frame_preprocess_nv12.spv");
const SHADER_P010_SPV: &[u8] = include_bytes!("shaders/frame_preprocess_p010.spv");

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

/// 头显 `31x31` 展开网格单轴第 `idx`（`0..=30`）个顶点的归一化屏幕位置。
pub fn et_aadt_grid_coord(idx: usize) -> f32 {
    if idx == 0 {
        0.0
    } else if idx >= 30 {
        1.0
    } else {
        ((idx + 1) as f32) * (1.0 / 32.0)
    }
}

fn et_aadt_vertex_uv(idx: usize, gaze: f32, large_tier: bool) -> f32 {
    let s = et_aadt_grid_coord(idx);
    let u = if s < 0.25 {
        2.0 * s * s
    } else if s > 0.75 {
        let d = 1.0 - s;
        1.0 - 2.0 * d * d
    } else {
        0.125 + 1.5 * (s - 0.25)
    };
    let g = gaze.clamp(0.1875, 0.8125);
    let lo_edge = g - 0.1875;
    let hi_edge = g + 0.1875;
    if large_tier {
        if u < lo_edge {
            0.64 * u
        } else if u < hi_edge {
            0.64 * lo_edge + 1.6 * (u - lo_edge)
        } else {
            0.64 * lo_edge + 0.6 + 0.64 * (u - hi_edge)
        }
    } else if u < lo_edge {
        0.8 * u
    } else if u < hi_edge {
        0.8 * lo_edge + (4.0 / 3.0) * (u - lo_edge)
    } else {
        0.8 * lo_edge + 0.5 + 0.8 * (u - hi_edge)
    }
}

/// 头显 `31x31` 分段线性网格正向展开函数：`screen_s in [0, 1] -> coded_uv in [0, 1]`。
pub fn forward_et_aadt_mesh_1d(screen_s: f32, gaze: f32, large_tier: bool) -> f32 {
    let s = screen_s.clamp(0.0, 1.0);
    if s <= 0.0 {
        return 0.0;
    }
    if s >= 1.0 {
        return 1.0;
    }
    for hi in 1..=30 {
        let s_lo = et_aadt_grid_coord(hi - 1);
        let s_hi = et_aadt_grid_coord(hi);
        if s <= s_hi || hi == 30 {
            let w_lo = et_aadt_vertex_uv(hi - 1, gaze, large_tier);
            let w_hi = et_aadt_vertex_uv(hi, gaze, large_tier);
            let t = (s - s_lo) / (s_hi - s_lo).max(1e-6);
            return (w_lo + t * (w_hi - w_lo)).clamp(0.0, 1.0);
        }
    }
    1.0
}

fn invert_et_aadt_gaze_curve(w: f32, gaze: f32, large_tier: bool) -> f32 {
    let g = gaze.clamp(0.1875, 0.8125);
    let lo_edge = g - 0.1875;
    let hi_edge = g + 0.1875;
    if large_tier {
        let w_lo = 0.64 * lo_edge;
        let w_hi = w_lo + 0.6;
        if w < w_lo {
            w / 0.64
        } else if w < w_hi {
            lo_edge + (w - w_lo) / 1.6
        } else {
            hi_edge + (w - w_hi) / 0.64
        }
    } else {
        let w_lo = 0.8 * lo_edge;
        let w_hi = w_lo + 0.5;
        if w < w_lo {
            w * 1.25
        } else if w < w_hi {
            lo_edge + (w - w_lo) * 0.75
        } else {
            hi_edge + (w - w_hi) * 1.25
        }
    }
}

fn invert_et_aadt_base_curve(u: f32) -> f32 {
    let uc = u.clamp(0.0, 1.0);
    if uc < 0.125 {
        (0.5 * uc).sqrt()
    } else if uc > 0.875 {
        1.0 - (0.5 * (1.0 - uc)).sqrt()
    } else {
        0.25 + (uc - 0.125) * (2.0 / 3.0)
    }
}

/// PC 侧 ET-AADT 网格预压缩无循环闭式解析反函数（与 `frame_preprocess.comp` 完全一致）：
/// `coded_uv in [0, 1] -> screen_s in [0, 1]`。
pub fn invert_et_aadt_mesh_1d(coded_norm: f32, gaze: f32, large_tier: bool) -> f32 {
    let w = coded_norm.clamp(0.0, 1.0);
    if w <= 0.0 {
        return 0.0;
    }
    if w >= 1.0 {
        return 1.0;
    }
    let u_cont = invert_et_aadt_gaze_curve(w, gaze, large_tier);
    let s_cont = invert_et_aadt_base_curve(u_cont);
    let mut lo = if s_cont < 0.0625 {
        0usize
    } else if s_cont >= 0.9375 {
        29usize
    } else {
        ((s_cont * 32.0).floor() as isize - 1).clamp(1, 28) as usize
    };
    let mut w_lo = et_aadt_vertex_uv(lo, gaze, large_tier);
    let mut w_hi = et_aadt_vertex_uv(lo + 1, gaze, large_tier);
    if w < w_lo && lo > 0 {
        lo -= 1;
        w_hi = w_lo;
        w_lo = et_aadt_vertex_uv(lo, gaze, large_tier);
    } else if w > w_hi && lo < 29 {
        lo += 1;
        w_lo = w_hi;
        w_hi = et_aadt_vertex_uv(lo + 1, gaze, large_tier);
    }
    let s_lo = et_aadt_grid_coord(lo);
    let s_hi = et_aadt_grid_coord(lo + 1);
    let frac = (w - w_lo) / (w_hi - w_lo).max(1e-6);
    (s_lo + frac * (s_hi - s_lo)).clamp(0.0, 1.0)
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
    ctx: Arc<VulkanGpuContext>,
    temp_view0: Option<vk::ImageView>,
    temp_view1: Option<vk::ImageView>,
    wait_sem: Option<vk::Semaphore>,
    gpu_completed: bool,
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
struct PreprocessPushConstants {
    src0_rect: [f32; 4],
    src1_rect: [f32; 4],
    dst_width: u32,
    dst_height: u32,
    mode: u32,
    flags: u32,
    coded_width: u32,
    coded_height: u32,
    warp_u: f32,
    warp_v: f32,
}

const _: () = assert!(std::mem::size_of::<PreprocessPushConstants>() == 64);

struct PlaneImage {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    width: u32,
    height: u32,
}

impl PlaneImage {
    fn destroy(self, dev: &ash::Device) {
        unsafe {
            dev.destroy_image_view(self.view, None);
            dev.destroy_image(self.image, None);
            dev.free_memory(self.memory, None);
        }
    }
}

/// ET-AADT 单眼硬件 Mipmap 桥接纹理（按单眼 `src_rect` 裁剪生成 mip 0..N，消除外围 16 点软采样及 SBS 接缝串色）。
struct MipBridgeTexture {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    width: u32,
    height: u32,
    mip_levels: u32,
    format: vk::Format,
}

impl MipBridgeTexture {
    fn destroy(self, dev: &ash::Device) {
        unsafe {
            dev.destroy_image_view(self.view, None);
            dev.destroy_image(self.image, None);
            dev.free_memory(self.memory, None);
        }
    }
}

#[derive(Clone, Copy)]
struct MipBridgePlan {
    image: vk::Image,
    view: vk::ImageView,
    src_rect_px: [i32; 4],
    width: u32,
    height: u32,
    mip_levels: u32,
}

/// 从 CPU 内存上传至 GPU 的暂存纹理（供 `wl_shm` 与 PipeWire `SPA_DATA_MemFd` 兜底路径使用）。
pub struct UploadedCpuImage {
    ctx: Arc<VulkanGpuContext>,
    pub image: vk::Image,
    memory: vk::DeviceMemory,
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

/// 统一 Vulkan Compute 帧预处理管线（2x2 宏块单次 Dispatch）。
pub struct FramePreprocessPass {
    ctx: Arc<VulkanGpuContext>,
    dst_width: u32,
    dst_height: u32,
    output_format: PreprocessOutputFormat,
    color_range: VideoColorRange,
    sampler: vk::Sampler,
    descriptor_set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline_nv12: vk::Pipeline,
    pipeline_p010: vk::Pipeline,
    descriptor_pool: vk::DescriptorPool,
    descriptor_set: vk::DescriptorSet,
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    dst_y: PlaneImage,
    dst_uv: PlaneImage,
    mip_bridge: Option<MipBridgeTexture>,
    planes_layout: vk::ImageLayout,
}

impl FramePreprocessPass {
    pub fn new(
        ctx: Arc<VulkanGpuContext>,
        dst_width: u32,
        dst_height: u32,
        output_format: PreprocessOutputFormat,
    ) -> Result<Self, PreprocessError> {
        let (dst_width, dst_height) = normalize_even_extent(dst_width, dst_height)?;
        let dev = ctx.device();

        struct PreprocessInitGuard<'a> {
            dev: &'a ash::Device,
            sampler: Option<vk::Sampler>,
            descriptor_set_layout: Option<vk::DescriptorSetLayout>,
            pipeline_layout: Option<vk::PipelineLayout>,
            pipeline_nv12: Option<vk::Pipeline>,
            pipeline_p010: Option<vk::Pipeline>,
            descriptor_pool: Option<vk::DescriptorPool>,
            command_pool: Option<vk::CommandPool>,
            fence: Option<vk::Fence>,
            dst_y: Option<PlaneImage>,
            dst_uv: Option<PlaneImage>,
        }
        impl Drop for PreprocessInitGuard<'_> {
            fn drop(&mut self) {
                if let Some(uv) = self.dst_uv.take() {
                    uv.destroy(self.dev);
                }
                if let Some(y) = self.dst_y.take() {
                    y.destroy(self.dev);
                }
                unsafe {
                    if let Some(f) = self.fence.take() {
                        self.dev.destroy_fence(f, None);
                    }
                    if let Some(cp) = self.command_pool.take() {
                        self.dev.destroy_command_pool(cp, None);
                    }
                    if let Some(dp) = self.descriptor_pool.take() {
                        self.dev.destroy_descriptor_pool(dp, None);
                    }
                    if let Some(p) = self.pipeline_p010.take() {
                        self.dev.destroy_pipeline(p, None);
                    }
                    if let Some(p) = self.pipeline_nv12.take() {
                        self.dev.destroy_pipeline(p, None);
                    }
                    if let Some(pl) = self.pipeline_layout.take() {
                        self.dev.destroy_pipeline_layout(pl, None);
                    }
                    if let Some(dsl) = self.descriptor_set_layout.take() {
                        self.dev.destroy_descriptor_set_layout(dsl, None);
                    }
                    if let Some(s) = self.sampler.take() {
                        self.dev.destroy_sampler(s, None);
                    }
                }
            }
        }

        let mut guard = PreprocessInitGuard {
            dev,
            sampler: None,
            descriptor_set_layout: None,
            pipeline_layout: None,
            pipeline_nv12: None,
            pipeline_p010: None,
            descriptor_pool: None,
            command_pool: None,
            fence: None,
            dst_y: None,
            dst_uv: None,
        };

        let sampler_ci = vk::SamplerCreateInfo::default()
            .mag_filter(vk::Filter::LINEAR)
            .min_filter(vk::Filter::LINEAR)
            .mipmap_mode(vk::SamplerMipmapMode::LINEAR)
            .min_lod(0.0)
            .max_lod(vk::LOD_CLAMP_NONE)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
        let sampler = unsafe { dev.create_sampler(&sampler_ci, None) }.map_err(|result| {
            PreprocessError::VkCall {
                op: "vkCreateSampler",
                result,
            }
        })?;
        guard.sampler = Some(sampler);

        let bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            vk::DescriptorSetLayoutBinding::default()
                .binding(2)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            vk::DescriptorSetLayoutBinding::default()
                .binding(3)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
        ];
        let dsl_ci = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        let descriptor_set_layout = unsafe { dev.create_descriptor_set_layout(&dsl_ci, None) }
            .map_err(|result| PreprocessError::VkCall {
                op: "vkCreateDescriptorSetLayout",
                result,
            })?;
        guard.descriptor_set_layout = Some(descriptor_set_layout);

        let push_range = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::COMPUTE,
            offset: 0,
            size: std::mem::size_of::<PreprocessPushConstants>() as u32,
        }];
        let set_layouts = [descriptor_set_layout];
        let pl_ci = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&set_layouts)
            .push_constant_ranges(&push_range);
        let pipeline_layout =
            unsafe { dev.create_pipeline_layout(&pl_ci, None) }.map_err(|result| {
                PreprocessError::VkCall {
                    op: "vkCreatePipelineLayout",
                    result,
                }
            })?;
        guard.pipeline_layout = Some(pipeline_layout);

        let pipeline_nv12 = create_compute_pipeline(dev, pipeline_layout, SHADER_NV12_SPV)?;
        guard.pipeline_nv12 = Some(pipeline_nv12);

        let pipeline_p010 = create_compute_pipeline(dev, pipeline_layout, SHADER_P010_SPV)?;
        guard.pipeline_p010 = Some(pipeline_p010);

        let pool_sizes = [
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: 2,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_IMAGE,
                descriptor_count: 2,
            },
        ];
        let dp_ci = vk::DescriptorPoolCreateInfo::default()
            .max_sets(1)
            .pool_sizes(&pool_sizes);
        let descriptor_pool =
            unsafe { dev.create_descriptor_pool(&dp_ci, None) }.map_err(|result| {
                PreprocessError::VkCall {
                    op: "vkCreateDescriptorPool",
                    result,
                }
            })?;
        guard.descriptor_pool = Some(descriptor_pool);

        let alloc_ds = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(descriptor_pool)
            .set_layouts(&set_layouts);
        let descriptor_set =
            unsafe { dev.allocate_descriptor_sets(&alloc_ds) }.map_err(|result| {
                PreprocessError::VkCall {
                    op: "vkAllocateDescriptorSets",
                    result,
                }
            })?[0];

        let cp_ci = vk::CommandPoolCreateInfo::default()
            .queue_family_index(ctx.graphics_compute_queue_family())
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let command_pool = unsafe { dev.create_command_pool(&cp_ci, None) }.map_err(|result| {
            PreprocessError::VkCall {
                op: "vkCreateCommandPool",
                result,
            }
        })?;
        guard.command_pool = Some(command_pool);

        let cb_ai = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let command_buffer = unsafe { dev.allocate_command_buffers(&cb_ai) }.map_err(|result| {
            PreprocessError::VkCall {
                op: "vkAllocateCommandBuffers",
                result,
            }
        })?[0];

        let fence = unsafe { dev.create_fence(&vk::FenceCreateInfo::default(), None) }.map_err(
            |result| PreprocessError::VkCall {
                op: "vkCreateFence",
                result,
            },
        )?;
        guard.fence = Some(fence);

        let (dst_y, dst_uv) = create_output_planes(&ctx, dst_width, dst_height, output_format)?;
        guard.dst_y = Some(dst_y);
        guard.dst_uv = Some(dst_uv);

        let sampler = guard.sampler.take().unwrap();
        let descriptor_set_layout = guard.descriptor_set_layout.take().unwrap();
        let pipeline_layout = guard.pipeline_layout.take().unwrap();
        let pipeline_nv12 = guard.pipeline_nv12.take().unwrap();
        let pipeline_p010 = guard.pipeline_p010.take().unwrap();
        let descriptor_pool = guard.descriptor_pool.take().unwrap();
        let command_pool = guard.command_pool.take().unwrap();
        let fence = guard.fence.take().unwrap();
        let dst_y = guard.dst_y.take().unwrap();
        let dst_uv = guard.dst_uv.take().unwrap();
        drop(guard);

        Ok(Self {
            ctx,
            dst_width,
            dst_height,
            output_format,
            color_range: VideoColorRange::Limited,
            sampler,
            descriptor_set_layout,
            pipeline_layout,
            pipeline_nv12,
            pipeline_p010,
            descriptor_pool,
            descriptor_set,
            command_pool,
            command_buffer,
            fence,
            dst_y,
            dst_uv,
            mip_bridge: None,
            planes_layout: vk::ImageLayout::UNDEFINED,
        })
    }

    pub const fn dst_width(&self) -> u32 {
        self.dst_width
    }

    pub const fn dst_height(&self) -> u32 {
        self.dst_height
    }

    pub const fn output_format(&self) -> PreprocessOutputFormat {
        self.output_format
    }

    pub const fn color_range(&self) -> VideoColorRange {
        self.color_range
    }

    pub fn set_color_range(&mut self, color_range: VideoColorRange) {
        self.color_range = color_range;
    }

    pub fn context(&self) -> &Arc<VulkanGpuContext> {
        &self.ctx
    }

    /// 热更新目标输出分辨率与编码格式（仅重建 Y/UV 输出平面图像，不重建着色器管线）。
    pub fn reconfigure(
        &mut self,
        new_width: u32,
        new_height: u32,
        new_format: PreprocessOutputFormat,
    ) -> Result<(), PreprocessError> {
        let (w, h) = normalize_even_extent(new_width, new_height)?;
        if w == self.dst_width && h == self.dst_height && new_format == self.output_format {
            return Ok(());
        }
        self.ctx.wait_graphics_compute_idle();
        let (new_y, new_uv) = create_output_planes(&self.ctx, w, h, new_format)?;
        let old_y = std::mem::replace(&mut self.dst_y, new_y);
        let old_uv = std::mem::replace(&mut self.dst_uv, new_uv);
        old_y.destroy(self.ctx.device());
        old_uv.destroy(self.ctx.device());
        self.dst_width = w;
        self.dst_height = h;
        self.output_format = new_format;
        self.planes_layout = vk::ImageLayout::UNDEFINED;
        Ok(())
    }

    /// 异步提交一次统一 GPU Compute 帧预处理（不执行 CPU `vkWaitForFences`，通过 `video_target.signal_semaphore`
    /// 直连下游 Vulkan Video 硬件编码队列提交）：
    /// - 当 `video_target` 提供 `direct_y_view` / `direct_uv_view` 时，Compute 着色器直接写入多平面视频编码源图像
    ///   （省去整图拷贝与单独清黑遍）；否则自动回退经 staging Y/UV 平面拷贝；
    /// - 返回的 [`PendingPreprocessSubmit`] 须保持存活直至下游 `encode_fence` 完成。
    pub fn submit_frame_async(
        &mut self,
        input: &PreprocessInputSource,
        visible_extent: Option<(u32, u32)>,
        wait_sync_fd: Option<OwnedFd>,
        video_target: Option<VideoPlaneCopyTarget>,
    ) -> Result<PendingPreprocessSubmit, PreprocessError> {
        self.submit_frame_with_warp_async(
            input,
            visible_extent,
            PreprocessWarpConfig::Linear,
            wait_sync_fd,
            video_target,
        )
    }

    pub fn submit_frame_with_warp_async(
        &mut self,
        input: &PreprocessInputSource,
        visible_extent: Option<(u32, u32)>,
        warp: PreprocessWarpConfig,
        wait_sync_fd: Option<OwnedFd>,
        video_target: Option<VideoPlaneCopyTarget>,
    ) -> Result<PendingPreprocessSubmit, PreprocessError> {
        self.submit_frame_internal(
            input,
            visible_extent,
            warp,
            wait_sync_fd,
            video_target,
            false,
        )
    }

    /// 执行一次统一 GPU Compute 帧预处理：
    /// 1. 若附带客户端 `SYNC_FD`，先通过 `VK_KHR_external_semaphore_fd` 导入并在 GPU 队列等待后再读源图；
    /// 2. 单次 Compute Dispatch 完成裁剪/SBS 拼接、双线性缩放与 NV12/P010 色彩转换；
    /// 3. 若指定 `video_target`，在同一次提交中写入/拷入多平面视频编码源图像并切至 `VIDEO_ENCODE_SRC_KHR`；
    /// 4. GPU 预处理读源完成后立即执行 `on_source_read_complete` 归还上游槽位为 `Free`。
    pub fn process_frame<F>(
        &mut self,
        input: &PreprocessInputSource,
        wait_sync_fd: Option<OwnedFd>,
        video_target: Option<VideoPlaneCopyTarget>,
        on_source_read_complete: F,
    ) -> Result<(), PreprocessError>
    where
        F: FnOnce(),
    {
        self.process_frame_with_visible_extent(
            input,
            None,
            wait_sync_fd,
            video_target,
            on_source_read_complete,
        )
    }

    /// 执行一次统一 GPU Compute 帧预处理，并允许指定小于编码表面尺寸的 `visible_extent`：
    /// 当桌面高度按 HEVC 64 像素向上对齐（如 `2160 -> 2176`、`1440 -> 1472`）时，
    /// 着色器在 `[0..visible_w, 0..visible_h]` 内执行双线性缩放与色彩转换，并将对齐余量直接写为 BT.709 纯黑。
    pub fn process_frame_with_visible_extent<F>(
        &mut self,
        input: &PreprocessInputSource,
        visible_extent: Option<(u32, u32)>,
        wait_sync_fd: Option<OwnedFd>,
        video_target: Option<VideoPlaneCopyTarget>,
        on_source_read_complete: F,
    ) -> Result<(), PreprocessError>
    where
        F: FnOnce(),
    {
        self.process_frame_with_warp(
            input,
            visible_extent,
            PreprocessWarpConfig::Linear,
            wait_sync_fd,
            video_target,
            on_source_read_complete,
        )
    }

    pub fn process_frame_with_warp<F>(
        &mut self,
        input: &PreprocessInputSource,
        visible_extent: Option<(u32, u32)>,
        warp: PreprocessWarpConfig,
        wait_sync_fd: Option<OwnedFd>,
        video_target: Option<VideoPlaneCopyTarget>,
        on_source_read_complete: F,
    ) -> Result<(), PreprocessError>
    where
        F: FnOnce(),
    {
        let mut pending = match self.submit_frame_internal(
            input,
            visible_extent,
            warp,
            wait_sync_fd,
            video_target,
            true,
        ) {
            Ok(p) => p,
            Err(err) => {
                on_source_read_complete();
                return Err(err);
            }
        };
        let wait_res = unsafe {
            self.ctx
                .device()
                .wait_for_fences(&[self.fence], true, 5_000_000_000)
                .map_err(|result| PreprocessError::VkCall {
                    op: "vkWaitForFences(preprocess)",
                    result,
                })
        };
        if wait_res.is_ok() {
            pending.mark_gpu_completed();
        }
        drop(pending);
        on_source_read_complete();
        wait_res
    }

    fn submit_frame_internal(
        &mut self,
        input: &PreprocessInputSource,
        visible_extent: Option<(u32, u32)>,
        warp: PreprocessWarpConfig,
        wait_sync_fd: Option<OwnedFd>,
        video_target: Option<VideoPlaneCopyTarget>,
        signal_fence: bool,
    ) -> Result<PendingPreprocessSubmit, PreprocessError> {
        let (active_w, active_h) = match visible_extent {
            Some((vw, vh)) => (
                (vw & !1).clamp(2, self.dst_width),
                (vh & !1).clamp(2, self.dst_height),
            ),
            None => (self.dst_width, self.dst_height),
        };
        let (src0, src1_opt, mode, swap_rb, flip_y) = match *input {
            PreprocessInputSource::Single {
                source,
                swap_rb,
                flip_y,
            } => (source, None, 0u32, swap_rb, flip_y),
            PreprocessInputSource::StereoSbs {
                left,
                right,
                swap_rb,
                flip_y,
            } => (left, Some(right), 1u32, swap_rb, flip_y),
        };

        // ET-AADT 单眼模式下按当前眼 `src_rect` 构建多级 Mipmap Bridge Texture，
        // 供着色器以 1 次硬件 `textureLod` 三线性采样替代外围 16 点软采样并避免 SBS 左右眼接缝串色。
        let mip_bridge_plan = if mode == 0
            && let PreprocessWarpConfig::EtAadt {
                src_extent: Some((tex_w, tex_h)),
                ..
            } = warp
            && tex_w >= 2
            && tex_h >= 2
            && format_supports_mipmap_blit(&self.ctx, src0.format)
        {
            let sx0 = (src0.src_rect.u0 * tex_w as f32)
                .round()
                .clamp(0.0, (tex_w - 1) as f32) as i32;
            let sy0 = (src0.src_rect.v0 * tex_h as f32)
                .round()
                .clamp(0.0, (tex_h - 1) as f32) as i32;
            let sx1 = ((src0.src_rect.u0 + src0.src_rect.du) * tex_w as f32)
                .round()
                .clamp((sx0 + 1) as f32, tex_w as f32) as i32;
            let sy1 = ((src0.src_rect.v0 + src0.src_rect.dv) * tex_h as f32)
                .round()
                .clamp((sy0 + 1) as f32, tex_h as f32) as i32;
            let bridge_w = (sx1 - sx0).max(1) as u32;
            let bridge_h = (sy1 - sy0).max(1) as u32;
            let mip_levels = ((bridge_w.max(bridge_h) as f32).log2().floor() as u32 + 1)
                .clamp(1, 5);
            if mip_levels > 1 {
                self.ensure_mip_bridge(bridge_w, bridge_h, mip_levels, src0.format)
                    .ok()
                    .map(|(image, view)| MipBridgePlan {
                        image,
                        view,
                        src_rect_px: [sx0, sy0, sx1, sy1],
                        width: bridge_w,
                        height: bridge_h,
                        mip_levels,
                    })
            } else {
                None
            }
        } else {
            None
        };

        let dev = self.ctx.device();
        let (view0, temp_view0) = if let Some(plan) = mip_bridge_plan {
            (plan.view, None)
        } else {
            match src0.cached_view {
                Some(v) => (v, None),
                None => {
                    let v = create_2d_layer_view(dev, src0.image, src0.format, src0.array_layer)?;
                    (v, Some(v))
                }
            }
        };
        let (view1, temp_view1) = if let Some(s1) = src1_opt {
            match s1.cached_view {
                Some(v) => (Some(v), None),
                None => match create_2d_layer_view(dev, s1.image, s1.format, s1.array_layer) {
                    Ok(v) => (Some(v), Some(v)),
                    Err(err) => {
                        if let Some(tv0) = temp_view0 {
                            unsafe {
                                dev.destroy_image_view(tv0, None);
                            }
                        }
                        return Err(err);
                    }
                },
            }
        } else {
            (None, None)
        };

        let wait_sem = match wait_sync_fd {
            Some(fd) => match self.ctx.import_sync_fd_semaphore(fd) {
                Ok(sem) => Some(sem),
                Err(err) => {
                    unsafe {
                        if let Some(tv1) = temp_view1 {
                            dev.destroy_image_view(tv1, None);
                        }
                        if let Some(tv0) = temp_view0 {
                            dev.destroy_image_view(tv0, None);
                        }
                    }
                    return Err(PreprocessError::Gpu(err));
                }
            },
            None => None,
        };

        let direct_storage = video_target.and_then(|t| {
            t.direct_y_view
                .zip(t.direct_uv_view)
                .map(|(y, uv)| (t, y, uv))
        });
        let (bound_y_view, bound_uv_view) = match direct_storage {
            Some((_, y_view, uv_view)) => (y_view, uv_view),
            None => (self.dst_y.view, self.dst_uv.view),
        };

        let submit_res = (|| -> Result<(), PreprocessError> {
            let img_info0 = [vk::DescriptorImageInfo {
                sampler: self.sampler,
                image_view: view0,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }];
            let img_info1 = [vk::DescriptorImageInfo {
                sampler: self.sampler,
                image_view: view1.unwrap_or(view0),
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }];
            let dst_y_info = [vk::DescriptorImageInfo {
                sampler: vk::Sampler::null(),
                image_view: bound_y_view,
                image_layout: vk::ImageLayout::GENERAL,
            }];
            let dst_uv_info = [vk::DescriptorImageInfo {
                sampler: vk::Sampler::null(),
                image_view: bound_uv_view,
                image_layout: vk::ImageLayout::GENERAL,
            }];

            let writes = [
                vk::WriteDescriptorSet::default()
                    .dst_set(self.descriptor_set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&img_info0),
                vk::WriteDescriptorSet::default()
                    .dst_set(self.descriptor_set)
                    .dst_binding(1)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&img_info1),
                vk::WriteDescriptorSet::default()
                    .dst_set(self.descriptor_set)
                    .dst_binding(2)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .image_info(&dst_y_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(self.descriptor_set)
                    .dst_binding(3)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .image_info(&dst_uv_info),
            ];
            unsafe {
                dev.update_descriptor_sets(&writes, &[]);
                if signal_fence {
                    dev.reset_fences(&[self.fence])
                        .map_err(|result| PreprocessError::VkCall {
                            op: "vkResetFences",
                            result,
                        })?;
                }
                dev.reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkResetCommandBuffer",
                        result,
                    })?;
                dev.begin_command_buffer(
                    self.command_buffer,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|result| PreprocessError::VkCall {
                    op: "vkBeginCommandBuffer",
                    result,
                })?;
            }

            // 1) 若启用 ET-AADT 硬件 Mipmap Bridge，先裁剪拷贝 mip 0 并逐级线性 Blit 生成完整 Mipmap 链
            if let Some(plan) = mip_bridge_plan {
                let to_blit_barriers = [
                    image_barrier(
                        src0.image,
                        vk::ImageAspectFlags::COLOR,
                        src0.array_layer,
                        src0.current_layout,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::AccessFlags::MEMORY_WRITE,
                        vk::AccessFlags::TRANSFER_READ,
                    ),
                    image_barrier_mips(
                        plan.image,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        plan.mip_levels,
                        0,
                        vk::ImageLayout::UNDEFINED,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::AccessFlags::empty(),
                        vk::AccessFlags::TRANSFER_WRITE,
                    ),
                ];
                unsafe {
                    dev.cmd_pipeline_barrier(
                        self.command_buffer,
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &to_blit_barriers,
                    );
                }

                // src0 -> plan.image (mip 0) 为同格式 1:1 整数像素区域裁剪拷贝，使用 cmd_copy_image 避免对导入图像要求 BLIT_SRC
                let copy_mip0 = [vk::ImageCopy {
                    src_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: src0.array_layer,
                        layer_count: 1,
                    },
                    src_offset: vk::Offset3D {
                        x: plan.src_rect_px[0],
                        y: plan.src_rect_px[1],
                        z: 0,
                    },
                    dst_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    dst_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                    extent: vk::Extent3D {
                        width: plan.width,
                        height: plan.height,
                        depth: 1,
                    },
                }];
                unsafe {
                    dev.cmd_copy_image(
                        self.command_buffer,
                        src0.image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        plan.image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &copy_mip0,
                    );
                }

                // 将原图恢复到 SHADER_READ_ONLY_OPTIMAL，确保共享同一张 SBS Swapchain 图像的右眼入口布局一致
                let restore_src0 = [image_barrier(
                    src0.image,
                    vk::ImageAspectFlags::COLOR,
                    src0.array_layer,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::TRANSFER_READ,
                    vk::AccessFlags::SHADER_READ | vk::AccessFlags::TRANSFER_READ,
                )];
                unsafe {
                    dev.cmd_pipeline_barrier(
                        self.command_buffer,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &restore_src0,
                    );
                }

                for level in 1..plan.mip_levels {
                    let prev_level = level - 1;
                    let prev_w = (plan.width >> prev_level).max(1) as i32;
                    let prev_h = (plan.height >> prev_level).max(1) as i32;
                    let cur_w = (plan.width >> level).max(1) as i32;
                    let cur_h = (plan.height >> level).max(1) as i32;

                    let prev_to_src = [image_barrier_mips(
                        plan.image,
                        vk::ImageAspectFlags::COLOR,
                        prev_level,
                        1,
                        0,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::AccessFlags::TRANSFER_WRITE,
                        vk::AccessFlags::TRANSFER_READ,
                    )];
                    unsafe {
                        dev.cmd_pipeline_barrier(
                            self.command_buffer,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::DependencyFlags::empty(),
                            &[],
                            &[],
                            &prev_to_src,
                        );
                    }

                    let mip_blit = [vk::ImageBlit {
                        src_subresource: vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: prev_level,
                            base_array_layer: 0,
                            layer_count: 1,
                        },
                        src_offsets: [
                            vk::Offset3D { x: 0, y: 0, z: 0 },
                            vk::Offset3D {
                                x: prev_w,
                                y: prev_h,
                                z: 1,
                            },
                        ],
                        dst_subresource: vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: level,
                            base_array_layer: 0,
                            layer_count: 1,
                        },
                        dst_offsets: [
                            vk::Offset3D { x: 0, y: 0, z: 0 },
                            vk::Offset3D {
                                x: cur_w,
                                y: cur_h,
                                z: 1,
                            },
                        ],
                    }];
                    unsafe {
                        dev.cmd_blit_image(
                            self.command_buffer,
                            plan.image,
                            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                            plan.image,
                            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                            &mip_blit,
                            vk::Filter::LINEAR,
                        );
                    }

                    let prev_to_shader = [image_barrier_mips(
                        plan.image,
                        vk::ImageAspectFlags::COLOR,
                        prev_level,
                        1,
                        0,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::AccessFlags::TRANSFER_READ,
                        vk::AccessFlags::SHADER_READ,
                    )];
                    unsafe {
                        dev.cmd_pipeline_barrier(
                            self.command_buffer,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::DependencyFlags::empty(),
                            &[],
                            &[],
                            &prev_to_shader,
                        );
                    }
                }

                let last_to_shader = [image_barrier_mips(
                    plan.image,
                    vk::ImageAspectFlags::COLOR,
                    plan.mip_levels - 1,
                    1,
                    0,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                )];
                unsafe {
                    dev.cmd_pipeline_barrier(
                        self.command_buffer,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &last_to_shader,
                    );
                }
            }

            // 转换源图与目标存储平面布局
            let mut pre_barriers = Vec::with_capacity(4);
            if mip_bridge_plan.is_none()
                && src0.current_layout != vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
            {
                pre_barriers.push(image_barrier(
                    src0.image,
                    vk::ImageAspectFlags::COLOR,
                    src0.array_layer,
                    src0.current_layout,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::MEMORY_WRITE,
                    vk::AccessFlags::SHADER_READ,
                ));
            }
            if let Some(s1) = src1_opt
                && (s1.image != src0.image || s1.array_layer != src0.array_layer)
                && s1.current_layout != vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
            {
                pre_barriers.push(image_barrier(
                    s1.image,
                    vk::ImageAspectFlags::COLOR,
                    s1.array_layer,
                    s1.current_layout,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::MEMORY_WRITE,
                    vk::AccessFlags::SHADER_READ,
                ));
            }
            if let Some((target, _, _)) = direct_storage {
                pre_barriers.push(image_barrier(
                    target.multiplanar_image,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::GENERAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::SHADER_WRITE,
                ));
            } else {
                pre_barriers.push(image_barrier(
                    self.dst_y.image,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::GENERAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::SHADER_WRITE,
                ));
                pre_barriers.push(image_barrier(
                    self.dst_uv.image,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::GENERAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::SHADER_WRITE,
                ));
            }

            unsafe {
                dev.cmd_pipeline_barrier(
                    self.command_buffer,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &pre_barriers,
                );
            }

            // 2) 单次 Compute Dispatch（2x2 宏块，覆盖完整 coded_width x coded_height，填充余量直接写黑）
            let pipeline = match self.output_format {
                PreprocessOutputFormat::Nv12 => self.pipeline_nv12,
                PreprocessOutputFormat::P010 => self.pipeline_p010,
            };
            let mut flags = 0u32;
            if is_srgb_format(src0.format) {
                flags |= 1;
            }
            if swap_rb {
                flags |= 2;
            }
            if flip_y {
                flags |= 4;
            }
            if self.color_range == VideoColorRange::Full {
                flags |= 8;
            }
            let (warp_u, warp_v) = match warp {
                PreprocessWarpConfig::Linear => (0.5, 0.5),
                PreprocessWarpConfig::EtAadt {
                    center_uv,
                    large_size,
                    ..
                } => {
                    flags |= 16;
                    if large_size {
                        flags |= 32;
                    }
                    let u = if center_uv[0].is_finite() {
                        center_uv[0].clamp(0.1875, 0.8125)
                    } else {
                        0.5
                    };
                    let v = if center_uv[1].is_finite() {
                        center_uv[1].clamp(0.1875, 0.8125)
                    } else {
                        0.5
                    };
                    (u, v)
                }
            };
            let s0_rect = if mip_bridge_plan.is_some() {
                PreprocessSourceRect::FULL
            } else {
                src0.src_rect
            };
            let s1_rect = src1_opt.map_or(s0_rect, |s| s.src_rect);
            let push = PreprocessPushConstants {
                src0_rect: [s0_rect.u0, s0_rect.v0, s0_rect.du, s0_rect.dv],
                src1_rect: [s1_rect.u0, s1_rect.v0, s1_rect.du, s1_rect.dv],
                dst_width: active_w,
                dst_height: active_h,
                mode,
                flags,
                coded_width: self.dst_width,
                coded_height: self.dst_height,
                warp_u,
                warp_v,
            };
            let push_bytes = unsafe {
                std::slice::from_raw_parts(
                    (&raw const push).cast::<u8>(),
                    std::mem::size_of::<PreprocessPushConstants>(),
                )
            };

            let groups_x = (self.dst_width / 2).div_ceil(16);
            let groups_y = (self.dst_height / 2).div_ceil(16);

            unsafe {
                dev.cmd_bind_pipeline(
                    self.command_buffer,
                    vk::PipelineBindPoint::COMPUTE,
                    pipeline,
                );
                dev.cmd_bind_descriptor_sets(
                    self.command_buffer,
                    vk::PipelineBindPoint::COMPUTE,
                    self.pipeline_layout,
                    0,
                    &[self.descriptor_set],
                    &[],
                );
                dev.cmd_push_constants(
                    self.command_buffer,
                    self.pipeline_layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    push_bytes,
                );
                dev.cmd_dispatch(self.command_buffer, groups_x, groups_y, 1);
            }

            // 3) 切换编码源图布局并完成队列族所有权释放（直写 STORAGE 路径零拷贝；否则经 staging 拷贝回退）
            if let Some((target, _, _)) = direct_storage {
                let src_qf = self.ctx.graphics_compute_queue_family();
                let (rel_src_qf, rel_dst_qf) = if target.target_queue_family != src_qf {
                    (src_qf, target.target_queue_family)
                } else {
                    (vk::QUEUE_FAMILY_IGNORED, vk::QUEUE_FAMILY_IGNORED)
                };
                let to_video = [vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::VIDEO_ENCODE_SRC_KHR)
                    .src_queue_family_index(rel_src_qf)
                    .dst_queue_family_index(rel_dst_qf)
                    .image(target.multiplanar_image)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                    .dst_access_mask(vk::AccessFlags::empty())];
                unsafe {
                    dev.cmd_pipeline_barrier(
                        self.command_buffer,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &to_video,
                    );
                }
            } else if let Some(target) = video_target {
                let pre_copy = [
                    image_barrier(
                        self.dst_y.image,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        vk::ImageLayout::GENERAL,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::AccessFlags::SHADER_WRITE,
                        vk::AccessFlags::TRANSFER_READ,
                    ),
                    image_barrier(
                        self.dst_uv.image,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        vk::ImageLayout::GENERAL,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::AccessFlags::SHADER_WRITE,
                        vk::AccessFlags::TRANSFER_READ,
                    ),
                    image_barrier(
                        target.multiplanar_image,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        vk::ImageLayout::UNDEFINED,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::AccessFlags::empty(),
                        vk::AccessFlags::TRANSFER_WRITE,
                    ),
                ];
                unsafe {
                    dev.cmd_pipeline_barrier(
                        self.command_buffer,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &pre_copy,
                    );
                }

                let copy_y = [vk::ImageCopy {
                    src_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    src_offset: vk::Offset3D::default(),
                    dst_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::PLANE_0,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    dst_offset: vk::Offset3D::default(),
                    extent: vk::Extent3D {
                        width: self.dst_width,
                        height: self.dst_height,
                        depth: 1,
                    },
                }];
                let copy_uv = [vk::ImageCopy {
                    src_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    src_offset: vk::Offset3D::default(),
                    dst_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::PLANE_1,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    dst_offset: vk::Offset3D::default(),
                    extent: vk::Extent3D {
                        width: self.dst_width / 2,
                        height: self.dst_height / 2,
                        depth: 1,
                    },
                }];
                unsafe {
                    dev.cmd_copy_image(
                        self.command_buffer,
                        self.dst_y.image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        target.multiplanar_image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &copy_y,
                    );
                    dev.cmd_copy_image(
                        self.command_buffer,
                        self.dst_uv.image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        target.multiplanar_image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &copy_uv,
                    );
                }

                let src_qf = self.ctx.graphics_compute_queue_family();
                let (rel_src_qf, rel_dst_qf) = if target.target_queue_family != src_qf {
                    (src_qf, target.target_queue_family)
                } else {
                    (vk::QUEUE_FAMILY_IGNORED, vk::QUEUE_FAMILY_IGNORED)
                };
                let to_video = [vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::VIDEO_ENCODE_SRC_KHR)
                    .src_queue_family_index(rel_src_qf)
                    .dst_queue_family_index(rel_dst_qf)
                    .image(target.multiplanar_image)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::empty())];
                unsafe {
                    dev.cmd_pipeline_barrier(
                        self.command_buffer,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &to_video,
                    );
                }
            }

            unsafe {
                dev.end_command_buffer(self.command_buffer)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkEndCommandBuffer",
                        result,
                    })?;
            }

            let cmd_bufs = [self.command_buffer];
            let wait_sems: Vec<vk::Semaphore> = wait_sem.into_iter().collect();
            // 使用 ALL_COMMANDS（覆盖命令缓冲开头的源图像布局转换屏障与 Compute 采样），
            // 确保客户端 GPU 队列未就绪前绝不提前触碰源图像及其 DCC/压缩元数据。
            let wait_stages: Vec<vk::PipelineStageFlags> =
                vec![vk::PipelineStageFlags::ALL_COMMANDS; wait_sems.len()];
            let sig_sems: Vec<vk::Semaphore> = video_target
                .and_then(|t| t.signal_semaphore)
                .into_iter()
                .collect();

            let mut submit = vk::SubmitInfo::default().command_buffers(&cmd_bufs);
            if !wait_sems.is_empty() {
                submit = submit
                    .wait_semaphores(&wait_sems)
                    .wait_dst_stage_mask(&wait_stages);
            }
            if !sig_sems.is_empty() {
                submit = submit.signal_semaphores(&sig_sems);
            }

            let submit_fence = if signal_fence {
                self.fence
            } else {
                vk::Fence::null()
            };
            unsafe {
                self.ctx
                    .submit_graphics_compute(&[submit], submit_fence)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkQueueSubmit(preprocess)",
                        result,
                    })?;
            }
            if direct_storage.is_none() {
                self.planes_layout = if video_target.is_some() {
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL
                } else {
                    vk::ImageLayout::GENERAL
                };
            }
            Ok(())
        })();

        match submit_res {
            Ok(()) => Ok(PendingPreprocessSubmit {
                ctx: Arc::clone(&self.ctx),
                temp_view0,
                temp_view1,
                wait_sem,
                gpu_completed: false,
            }),
            Err(err) => {
                unsafe {
                    if let Some(sem) = wait_sem {
                        dev.destroy_semaphore(sem, None);
                    }
                    if let Some(tv1) = temp_view1 {
                        dev.destroy_image_view(tv1, None);
                    }
                    if let Some(tv0) = temp_view0 {
                        dev.destroy_image_view(tv0, None);
                    }
                }
                Err(err)
            }
        }
    }

    /// 将当前预处理输出的 Y / UV 平面回读到 CPU（用于校验单测与色彩精度断言）。
    pub fn readback_planes_cpu(&mut self) -> Result<(Vec<u8>, Vec<u8>), PreprocessError> {
        let y_bytes = self.dst_y.width as usize
            * self.dst_y.height as usize
            * self.output_format.bytes_per_y_sample();
        let uv_bytes = self.dst_uv.width as usize
            * self.dst_uv.height as usize
            * self.output_format.bytes_per_uv_pair();
        let old_layout = self.planes_layout;
        let y_data = self.readback_single_plane(
            self.dst_y.image,
            self.dst_y.width,
            self.dst_y.height,
            y_bytes,
            old_layout,
        )?;
        let uv_data = self.readback_single_plane(
            self.dst_uv.image,
            self.dst_uv.width,
            self.dst_uv.height,
            uv_bytes,
            old_layout,
        )?;
        self.planes_layout = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
        Ok((y_data, uv_data))
    }

    fn readback_single_plane(
        &mut self,
        image: vk::Image,
        width: u32,
        height: u32,
        byte_len: usize,
        old_layout: vk::ImageLayout,
    ) -> Result<Vec<u8>, PreprocessError> {
        let dev = self.ctx.device();
        let (buf, mem) = create_host_buffer(
            &self.ctx,
            byte_len as vk::DeviceSize,
            vk::BufferUsageFlags::TRANSFER_DST,
        )?;

        let copy_res = (|| -> Result<Vec<u8>, PreprocessError> {
            unsafe {
                dev.reset_fences(&[self.fence])
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkResetFences",
                        result,
                    })?;
                dev.reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkResetCommandBuffer",
                        result,
                    })?;
                dev.begin_command_buffer(
                    self.command_buffer,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|result| PreprocessError::VkCall {
                    op: "vkBeginCommandBuffer",
                    result,
                })?;

                if old_layout != vk::ImageLayout::TRANSFER_SRC_OPTIMAL {
                    let to_src = [image_barrier(
                        image,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        old_layout,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::AccessFlags::SHADER_WRITE,
                        vk::AccessFlags::TRANSFER_READ,
                    )];
                    dev.cmd_pipeline_barrier(
                        self.command_buffer,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &to_src,
                    );
                }

                let region = [vk::BufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    },
                }];
                dev.cmd_copy_image_to_buffer(
                    self.command_buffer,
                    image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    buf,
                    &region,
                );
                dev.end_command_buffer(self.command_buffer)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkEndCommandBuffer",
                        result,
                    })?;

                let cbs = [self.command_buffer];
                let submit = [vk::SubmitInfo::default().command_buffers(&cbs)];
                self.ctx
                    .submit_graphics_compute(&submit, self.fence)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkQueueSubmit(readback)",
                        result,
                    })?;
                dev.wait_for_fences(&[self.fence], true, 5_000_000_000)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkWaitForFences(readback)",
                        result,
                    })?;

                let ptr = dev
                    .map_memory(
                        mem,
                        0,
                        byte_len as vk::DeviceSize,
                        vk::MemoryMapFlags::empty(),
                    )
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkMapMemory(readback)",
                        result,
                    })?;
                let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), byte_len);
                let out = slice.to_vec();
                dev.unmap_memory(mem);
                Ok(out)
            }
        })();

        unsafe {
            dev.destroy_buffer(buf, None);
            dev.free_memory(mem, None);
        }
        copy_res
    }

    /// 将 CPU 侧 RGBA/BGRA 像素帧（如 `wl_shm` / PipeWire `SPA_DATA_MemFd` 兜底帧）上传为 GPU 纹理供预处理读取。
    pub fn upload_cpu_pixels(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        row_stride_bytes: u32,
        format: vk::Format,
    ) -> Result<UploadedCpuImage, PreprocessError> {
        let min_row = width.saturating_mul(4) as usize;
        let stride = (row_stride_bytes as usize).max(min_row);
        let needed_src = stride.saturating_mul(height as usize);
        if width == 0 || height == 0 || pixels.len() < needed_src {
            return Err(PreprocessError::InvalidParam(format!(
                "CPU pixel buffer too small: {width}x{height} stride={stride} len={}",
                pixels.len()
            )));
        }

        let dev = self.ctx.device();
        let packed_len = min_row * height as usize;
        let (staging_buf, staging_mem) = create_host_buffer(
            &self.ctx,
            packed_len as vk::DeviceSize,
            vk::BufferUsageFlags::TRANSFER_SRC,
        )?;

        let img_ci = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(
                vk::ImageUsageFlags::TRANSFER_SRC
                    | vk::ImageUsageFlags::TRANSFER_DST
                    | vk::ImageUsageFlags::SAMPLED,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);

        let image = match unsafe { dev.create_image(&img_ci, None) } {
            Ok(im) => im,
            Err(result) => {
                unsafe {
                    dev.destroy_buffer(staging_buf, None);
                    dev.free_memory(staging_mem, None);
                }
                return Err(PreprocessError::VkCall {
                    op: "vkCreateImage(upload)",
                    result,
                });
            }
        };

        let reqs = unsafe { dev.get_image_memory_requirements(image) };
        let Some(mem_idx) = self
            .ctx
            .find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| {
                self.ctx
                    .find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
            })
        else {
            unsafe {
                dev.destroy_image(image, None);
                dev.destroy_buffer(staging_buf, None);
                dev.free_memory(staging_mem, None);
            }
            return Err(PreprocessError::InvalidParam(
                "no compatible Vulkan memory type found for upload texture".to_owned(),
            ));
        };

        let alloc_ci = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_idx);
        let memory = match unsafe { dev.allocate_memory(&alloc_ci, None) } {
            Ok(m) => m,
            Err(result) => {
                unsafe {
                    dev.destroy_image(image, None);
                    dev.destroy_buffer(staging_buf, None);
                    dev.free_memory(staging_mem, None);
                }
                return Err(PreprocessError::VkCall {
                    op: "vkAllocateMemory(upload)",
                    result,
                });
            }
        };

        let upload_res = (|| -> Result<(), PreprocessError> {
            unsafe {
                dev.bind_image_memory(image, memory, 0).map_err(|result| {
                    PreprocessError::VkCall {
                        op: "vkBindImageMemory(upload)",
                        result,
                    }
                })?;
                let ptr = dev
                    .map_memory(
                        staging_mem,
                        0,
                        packed_len as vk::DeviceSize,
                        vk::MemoryMapFlags::empty(),
                    )
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkMapMemory(upload)",
                        result,
                    })?;
                let dst = std::slice::from_raw_parts_mut(ptr.cast::<u8>(), packed_len);
                for row in 0..(height as usize) {
                    let src_off = row * stride;
                    let dst_off = row * min_row;
                    dst[dst_off..dst_off + min_row]
                        .copy_from_slice(&pixels[src_off..src_off + min_row]);
                }
                dev.unmap_memory(staging_mem);

                dev.reset_fences(&[self.fence])
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkResetFences",
                        result,
                    })?;
                dev.reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkResetCommandBuffer",
                        result,
                    })?;
                dev.begin_command_buffer(
                    self.command_buffer,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|result| PreprocessError::VkCall {
                    op: "vkBeginCommandBuffer",
                    result,
                })?;

                let to_dst = [image_barrier(
                    image,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::TRANSFER_WRITE,
                )];
                dev.cmd_pipeline_barrier(
                    self.command_buffer,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_dst,
                );

                let region = [vk::BufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    },
                }];
                dev.cmd_copy_buffer_to_image(
                    self.command_buffer,
                    staging_buf,
                    image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &region,
                );

                let to_read = [image_barrier(
                    image,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                )];
                dev.cmd_pipeline_barrier(
                    self.command_buffer,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_read,
                );

                dev.end_command_buffer(self.command_buffer)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkEndCommandBuffer",
                        result,
                    })?;

                let cbs = [self.command_buffer];
                let submit = [vk::SubmitInfo::default().command_buffers(&cbs)];
                self.ctx
                    .submit_graphics_compute(&submit, self.fence)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkQueueSubmit(upload)",
                        result,
                    })?;
                dev.wait_for_fences(&[self.fence], true, 5_000_000_000)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkWaitForFences(upload)",
                        result,
                    })?;
            }
            Ok(())
        })();

        unsafe {
            dev.destroy_buffer(staging_buf, None);
            dev.free_memory(staging_mem, None);
        }

        match upload_res {
            Ok(()) => match create_2d_layer_view(dev, image, format, 0) {
                Ok(view) => Ok(UploadedCpuImage {
                    ctx: Arc::clone(&self.ctx),
                    image,
                    memory,
                    view,
                    width,
                    height,
                    format,
                }),
                Err(err) => {
                    unsafe {
                        dev.destroy_image(image, None);
                        dev.free_memory(memory, None);
                    }
                    Err(err)
                }
            },
            Err(err) => {
                unsafe {
                    dev.destroy_image(image, None);
                    dev.free_memory(memory, None);
                }
                Err(err)
            }
        }
    }
    fn ensure_mip_bridge(
        &mut self,
        width: u32,
        height: u32,
        mip_levels: u32,
        format: vk::Format,
    ) -> Result<(vk::Image, vk::ImageView), PreprocessError> {
        if let Some(existing) = self.mip_bridge.as_ref()
            && existing.width == width
            && existing.height == height
            && existing.mip_levels == mip_levels
            && existing.format == format
        {
            return Ok((existing.image, existing.view));
        }

        self.ctx.wait_graphics_compute_idle();
        if let Some(old) = self.mip_bridge.take() {
            old.destroy(self.ctx.device());
        }

        let created = create_mip_bridge_texture(&self.ctx, width, height, mip_levels, format)?;
        let res = (created.image, created.view);
        self.mip_bridge = Some(created);
        Ok(res)
    }
}

impl Drop for FramePreprocessPass {
    fn drop(&mut self) {
        self.ctx.wait_graphics_compute_idle();
        let dev = self.ctx.device();
        if let Some(bridge) = self.mip_bridge.take() {
            bridge.destroy(dev);
        }
        unsafe {
            dev.destroy_image_view(self.dst_y.view, None);
            dev.destroy_image(self.dst_y.image, None);
            dev.free_memory(self.dst_y.memory, None);
            dev.destroy_image_view(self.dst_uv.view, None);
            dev.destroy_image(self.dst_uv.image, None);
            dev.free_memory(self.dst_uv.memory, None);
            dev.destroy_fence(self.fence, None);
            dev.destroy_command_pool(self.command_pool, None);
            dev.destroy_descriptor_pool(self.descriptor_pool, None);
            dev.destroy_pipeline(self.pipeline_p010, None);
            dev.destroy_pipeline(self.pipeline_nv12, None);
            dev.destroy_pipeline_layout(self.pipeline_layout, None);
            dev.destroy_descriptor_set_layout(self.descriptor_set_layout, None);
            dev.destroy_sampler(self.sampler, None);
        }
    }
}

fn normalize_even_extent(w: u32, h: u32) -> Result<(u32, u32), PreprocessError> {
    if w < 2 || h < 2 {
        return Err(PreprocessError::InvalidParam(format!(
            "preprocess output resolution too small: {w}x{h} (minimum 2x2)"
        )));
    }
    Ok((w & !1, h & !1))
}

fn is_srgb_format(fmt: vk::Format) -> bool {
    matches!(
        fmt,
        vk::Format::R8G8B8A8_SRGB | vk::Format::B8G8R8A8_SRGB | vk::Format::A8B8G8R8_SRGB_PACK32
    )
}

fn create_compute_pipeline(
    dev: &ash::Device,
    layout: vk::PipelineLayout,
    spv_bytes: &[u8],
) -> Result<vk::Pipeline, PreprocessError> {
    if !spv_bytes.len().is_multiple_of(4) || spv_bytes.is_empty() {
        return Err(PreprocessError::InvalidParam(
            "SPIR-V bytecode length is not 4-byte aligned".to_owned(),
        ));
    }
    let words: Vec<u32> = spv_bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect();
    let sm_ci = vk::ShaderModuleCreateInfo::default().code(&words);
    let module = unsafe { dev.create_shader_module(&sm_ci, None) }.map_err(|result| {
        PreprocessError::VkCall {
            op: "vkCreateShaderModule",
            result,
        }
    })?;

    let stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(module)
        .name(c"main");
    let cp_ci = [vk::ComputePipelineCreateInfo::default()
        .stage(stage)
        .layout(layout)];
    let pipe_res = unsafe { dev.create_compute_pipelines(vk::PipelineCache::null(), &cp_ci, None) };
    unsafe {
        dev.destroy_shader_module(module, None);
    }
    match pipe_res {
        Ok(pipes) => Ok(pipes[0]),
        Err((_, result)) => Err(PreprocessError::VkCall {
            op: "vkCreateComputePipelines",
            result,
        }),
    }
}

fn create_output_planes(
    ctx: &VulkanGpuContext,
    width: u32,
    height: u32,
    format: PreprocessOutputFormat,
) -> Result<(PlaneImage, PlaneImage), PreprocessError> {
    let y = create_storage_plane(ctx, width, height, format.y_plane_vk_format())?;
    let uv = match create_storage_plane(ctx, width / 2, height / 2, format.uv_plane_vk_format()) {
        Ok(p) => p,
        Err(err) => {
            y.destroy(ctx.device());
            return Err(err);
        }
    };
    Ok((y, uv))
}

fn create_storage_plane(
    ctx: &VulkanGpuContext,
    width: u32,
    height: u32,
    format: vk::Format,
) -> Result<PlaneImage, PreprocessError> {
    let dev = ctx.device();
    let img_ci = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(
            vk::ImageUsageFlags::STORAGE
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST,
        )
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);

    let image =
        unsafe { dev.create_image(&img_ci, None) }.map_err(|result| PreprocessError::VkCall {
            op: "vkCreateImage(plane)",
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
        return Err(PreprocessError::InvalidParam(
            "no compatible Vulkan memory type found for storage plane".to_owned(),
        ));
    };

    let alloc_ci = vk::MemoryAllocateInfo::default()
        .allocation_size(reqs.size)
        .memory_type_index(mem_idx);
    let memory = match unsafe { dev.allocate_memory(&alloc_ci, None) } {
        Ok(m) => m,
        Err(result) => {
            unsafe {
                dev.destroy_image(image, None);
            }
            return Err(PreprocessError::VkCall {
                op: "vkAllocateMemory(plane)",
                result,
            });
        }
    };
    if let Err(result) = unsafe { dev.bind_image_memory(image, memory, 0) } {
        unsafe {
            dev.destroy_image(image, None);
            dev.free_memory(memory, None);
        }
        return Err(PreprocessError::VkCall {
            op: "vkBindImageMemory(plane)",
            result,
        });
    }
    let view = match create_2d_layer_view(dev, image, format, 0) {
        Ok(v) => v,
        Err(err) => {
            unsafe {
                dev.destroy_image(image, None);
                dev.free_memory(memory, None);
            }
            return Err(err);
        }
    };
    Ok(PlaneImage {
        image,
        memory,
        view,
        width,
        height,
    })
}

fn create_2d_layer_view(
    dev: &ash::Device,
    image: vk::Image,
    format: vk::Format,
    array_layer: u32,
) -> Result<vk::ImageView, PreprocessError> {
    let view_ci = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: array_layer,
            layer_count: 1,
        });
    unsafe { dev.create_image_view(&view_ci, None) }.map_err(|result| PreprocessError::VkCall {
        op: "vkCreateImageView",
        result,
    })
}

fn create_host_buffer(
    ctx: &VulkanGpuContext,
    size: vk::DeviceSize,
    usage: vk::BufferUsageFlags,
) -> Result<(vk::Buffer, vk::DeviceMemory), PreprocessError> {
    let dev = ctx.device();
    let buf_ci = vk::BufferCreateInfo::default()
        .size(size.max(16))
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let buf =
        unsafe { dev.create_buffer(&buf_ci, None) }.map_err(|result| PreprocessError::VkCall {
            op: "vkCreateBuffer",
            result,
        })?;
    let reqs = unsafe { dev.get_buffer_memory_requirements(buf) };
    let Some(mem_idx) = ctx.find_memory_type_index(
        reqs.memory_type_bits,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    ) else {
        unsafe {
            dev.destroy_buffer(buf, None);
        }
        return Err(PreprocessError::InvalidParam(
            "no HOST_VISIBLE | HOST_COHERENT memory type found".to_owned(),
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
            return Err(PreprocessError::VkCall {
                op: "vkAllocateMemory(staging)",
                result,
            });
        }
    };
    if let Err(result) = unsafe { dev.bind_buffer_memory(buf, mem, 0) } {
        unsafe {
            dev.destroy_buffer(buf, None);
            dev.free_memory(mem, None);
        }
        return Err(PreprocessError::VkCall {
            op: "vkBindBufferMemory(staging)",
            result,
        });
    }
    Ok((buf, mem))
}

fn image_barrier(
    image: vk::Image,
    aspect_mask: vk::ImageAspectFlags,
    array_layer: u32,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
) -> vk::ImageMemoryBarrier<'static> {
    image_barrier_mips(
        image,
        aspect_mask,
        0,
        1,
        array_layer,
        old_layout,
        new_layout,
        src_access,
        dst_access,
    )
}

#[allow(clippy::too_many_arguments)]
fn image_barrier_mips(
    image: vk::Image,
    aspect_mask: vk::ImageAspectFlags,
    base_mip_level: u32,
    level_count: u32,
    array_layer: u32,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default()
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask,
            base_mip_level,
            level_count,
            base_array_layer: array_layer,
            layer_count: 1,
        })
        .src_access_mask(src_access)
        .dst_access_mask(dst_access)
}

fn format_supports_mipmap_blit(ctx: &VulkanGpuContext, format: vk::Format) -> bool {
    let props = unsafe {
        ctx.instance()
            .get_physical_device_format_properties(ctx.physical_device(), format)
    };
    let required = vk::FormatFeatureFlags::BLIT_SRC
        | vk::FormatFeatureFlags::BLIT_DST
        | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
    props.optimal_tiling_features.contains(required)
}

fn create_mip_bridge_texture(
    ctx: &VulkanGpuContext,
    width: u32,
    height: u32,
    mip_levels: u32,
    format: vk::Format,
) -> Result<MipBridgeTexture, PreprocessError> {
    let dev = ctx.device();
    let img_ci = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(mip_levels)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(
            vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST
                | vk::ImageUsageFlags::SAMPLED,
        )
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);

    let image =
        unsafe { dev.create_image(&img_ci, None) }.map_err(|result| PreprocessError::VkCall {
            op: "vkCreateImage(mip_bridge)",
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
        return Err(PreprocessError::InvalidParam(
            "no compatible Vulkan memory type found for mip bridge texture".to_owned(),
        ));
    };

    let alloc_ci = vk::MemoryAllocateInfo::default()
        .allocation_size(reqs.size)
        .memory_type_index(mem_idx);
    let memory = match unsafe { dev.allocate_memory(&alloc_ci, None) } {
        Ok(m) => m,
        Err(result) => {
            unsafe {
                dev.destroy_image(image, None);
            }
            return Err(PreprocessError::VkCall {
                op: "vkAllocateMemory(mip_bridge)",
                result,
            });
        }
    };
    if let Err(result) = unsafe { dev.bind_image_memory(image, memory, 0) } {
        unsafe {
            dev.destroy_image(image, None);
            dev.free_memory(memory, None);
        }
        return Err(PreprocessError::VkCall {
            op: "vkBindImageMemory(mip_bridge)",
            result,
        });
    }
    let view_ci = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: mip_levels,
            base_array_layer: 0,
            layer_count: 1,
        });
    let view = match unsafe { dev.create_image_view(&view_ci, None) } {
        Ok(v) => v,
        Err(result) => {
            unsafe {
                dev.destroy_image(image, None);
                dev.free_memory(memory, None);
            }
            return Err(PreprocessError::VkCall {
                op: "vkCreateImageView(mip_bridge)",
                result,
            });
        }
    };
    Ok(MipBridgeTexture {
        image,
        memory,
        view,
        width,
        height,
        mip_levels,
        format,
    })
}

#[cfg(test)]
mod tests {
    use super::{et_aadt_grid_coord, forward_et_aadt_mesh_1d, invert_et_aadt_mesh_1d};

    #[test]
    fn et_aadt_mesh_forward_and_inverse_are_exact_piecewise_inverses() {
        assert_eq!(et_aadt_grid_coord(0), 0.0);
        assert!((et_aadt_grid_coord(1) - 2.0 / 32.0).abs() < 1e-6);
        assert!((et_aadt_grid_coord(29) - 30.0 / 32.0).abs() < 1e-6);
        assert_eq!(et_aadt_grid_coord(30), 1.0);

        for large_tier in [false, true] {
            for gaze in [0.1875_f32, 0.375, 0.5, 0.625, 0.8125] {
                let mut prev_s = -1.0_f32;
                for step in 0..=400 {
                    let w = (step as f32) / 400.0;
                    let s = invert_et_aadt_mesh_1d(w, gaze, large_tier);
                    assert!(
                        s >= prev_s - 1e-6,
                        "inverse curve must be monotonic: w={w}, gaze={gaze}, large={large_tier}"
                    );
                    prev_s = s;
                    let roundtrip_w = forward_et_aadt_mesh_1d(s, gaze, large_tier);
                    assert!(
                        (roundtrip_w - w).abs() < 2e-5,
                        "forward(invert(w)) mismatch at w={w}, gaze={gaze}, large={large_tier}: got {roundtrip_w}"
                    );
                }
            }
        }

        // Foveal center slope check: 2.0x for standard tier (<3000 -> 1/2 coded), 2.4x for high-res tier (>=3000 -> 5/12 coded)
        let w_std_lo = forward_et_aadt_mesh_1d(0.48, 0.5, false);
        let w_std_hi = forward_et_aadt_mesh_1d(0.52, 0.5, false);
        let slope_std = (w_std_hi - w_std_lo) / 0.04;
        assert!((slope_std - 2.0).abs() < 1e-4, "slope_std={slope_std}");

        let w_hi_lo = forward_et_aadt_mesh_1d(0.48, 0.5, true);
        let w_hi_hi = forward_et_aadt_mesh_1d(0.52, 0.5, true);
        let slope_large = (w_hi_hi - w_hi_lo) / 0.04;
        assert!(
            (slope_large - 2.4).abs() < 1e-4,
            "slope_large={slope_large}"
        );
    }
}
