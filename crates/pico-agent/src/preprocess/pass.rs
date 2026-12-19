use std::os::unix::io::OwnedFd;
use std::sync::Arc;

use ash::vk;

use super::types::{
    MipBridgeTexture, PendingPreprocessSubmit, PlaneImage, PreprocessError, PreprocessInputSource,
    PreprocessOutputFormat, PreprocessPushConstants, PreprocessWarpConfig, VideoColorRange,
    VideoPlaneCopyTarget,
};
use super::vulkan_helpers::{create_compute_pipeline, create_output_planes, normalize_even_extent};
use crate::gpu_vulkan::VulkanGpuContext;

/// 统一 Vulkan Compute 帧预处理管线（2x2 宏块单次 Dispatch）。
pub struct FramePreprocessPass {
    pub(super) ctx: Arc<VulkanGpuContext>,
    pub(super) dst_width: u32,
    pub(super) dst_height: u32,
    pub(super) output_format: PreprocessOutputFormat,
    pub(super) color_range: VideoColorRange,
    pub(super) sampler: vk::Sampler,
    pub(super) descriptor_set_layout: vk::DescriptorSetLayout,
    pub(super) pipeline_layout: vk::PipelineLayout,
    pub(super) pipeline_nv12: vk::Pipeline,
    pub(super) pipeline_p010: vk::Pipeline,
    pub(super) descriptor_pool: vk::DescriptorPool,
    pub(super) descriptor_set: vk::DescriptorSet,
    pub(super) command_pool: vk::CommandPool,
    pub(super) command_buffer: vk::CommandBuffer,
    pub(super) fence: vk::Fence,
    pub(super) dst_y: PlaneImage,
    pub(super) dst_uv: PlaneImage,
    pub(super) mip_bridge: Option<MipBridgeTexture>,
    pub(super) planes_layout: vk::ImageLayout,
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

        let pipeline_nv12 = create_compute_pipeline(dev, pipeline_layout, super::SHADER_NV12_SPV)?;
        guard.pipeline_nv12 = Some(pipeline_nv12);

        let pipeline_p010 = create_compute_pipeline(dev, pipeline_layout, super::SHADER_P010_SPV)?;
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
