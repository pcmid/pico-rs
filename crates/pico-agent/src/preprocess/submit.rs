use std::os::unix::io::OwnedFd;
use std::sync::Arc;

use ash::vk;

use super::pass::FramePreprocessPass;
use super::submit_steps::{record_mip_bridge_blit, record_video_target_handoff};
use super::types::{
    MipBridgePlan, PendingPreprocessSubmit, PreprocessError, PreprocessInputSource,
    PreprocessOutputFormat, PreprocessPushConstants, PreprocessSourceRect, PreprocessWarpConfig,
    VideoColorRange, VideoPlaneCopyTarget,
};
use super::vulkan_helpers::{
    create_2d_layer_view, format_supports_mipmap_blit, image_barrier, is_srgb_format,
};

impl FramePreprocessPass {
    pub(super) fn submit_frame_internal(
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
            let mip_levels =
                ((bridge_w.max(bridge_h) as f32).log2().floor() as u32 + 1).clamp(1, 5);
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
                record_mip_bridge_blit(dev, self.command_buffer, src0, plan);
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
            record_video_target_handoff(
                dev,
                self.command_buffer,
                self.ctx.graphics_compute_queue_family(),
                self.dst_width,
                self.dst_height,
                self.dst_y.image,
                self.dst_uv.image,
                direct_storage,
                video_target,
            );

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
}
