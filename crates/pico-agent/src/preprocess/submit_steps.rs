use ash::vk;

use super::types::{MipBridgePlan, PreprocessTextureViewDesc, VideoPlaneCopyTarget};
use super::vulkan_helpers::{image_barrier, image_barrier_mips};

pub(super) fn record_mip_bridge_blit(
    dev: &ash::Device,
    command_buffer: vk::CommandBuffer,
    src0: PreprocessTextureViewDesc,
    plan: MipBridgePlan,
) {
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
            command_buffer,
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
            command_buffer,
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
            command_buffer,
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
                command_buffer,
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
                command_buffer,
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
                command_buffer,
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
            command_buffer,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &last_to_shader,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_video_target_handoff(
    dev: &ash::Device,
    command_buffer: vk::CommandBuffer,
    graphics_compute_queue_family: u32,
    dst_width: u32,
    dst_height: u32,
    dst_y_image: vk::Image,
    dst_uv_image: vk::Image,
    direct_storage: Option<(VideoPlaneCopyTarget, vk::ImageView, vk::ImageView)>,
    video_target: Option<VideoPlaneCopyTarget>,
) {
    if let Some((target, _, _)) = direct_storage {
        let src_qf = graphics_compute_queue_family;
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
                command_buffer,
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
                dst_y_image,
                vk::ImageAspectFlags::COLOR,
                0,
                vk::ImageLayout::GENERAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::SHADER_WRITE,
                vk::AccessFlags::TRANSFER_READ,
            ),
            image_barrier(
                dst_uv_image,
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
                command_buffer,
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
                width: dst_width,
                height: dst_height,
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
                width: dst_width / 2,
                height: dst_height / 2,
                depth: 1,
            },
        }];
        unsafe {
            dev.cmd_copy_image(
                command_buffer,
                dst_y_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                target.multiplanar_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &copy_y,
            );
            dev.cmd_copy_image(
                command_buffer,
                dst_uv_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                target.multiplanar_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &copy_uv,
            );
        }

        let src_qf = graphics_compute_queue_family;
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
                command_buffer,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_video,
            );
        }
    }
}
