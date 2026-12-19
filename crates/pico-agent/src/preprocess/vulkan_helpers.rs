use ash::vk;

use super::types::{MipBridgeTexture, PlaneImage, PreprocessError, PreprocessOutputFormat};
use crate::gpu_vulkan::VulkanGpuContext;

pub(super) fn normalize_even_extent(w: u32, h: u32) -> Result<(u32, u32), PreprocessError> {
    if w < 2 || h < 2 {
        return Err(PreprocessError::InvalidParam(format!(
            "preprocess output resolution too small: {w}x{h} (minimum 2x2)"
        )));
    }
    Ok((w & !1, h & !1))
}

pub(super) fn is_srgb_format(fmt: vk::Format) -> bool {
    matches!(
        fmt,
        vk::Format::R8G8B8A8_SRGB | vk::Format::B8G8R8A8_SRGB | vk::Format::A8B8G8R8_SRGB_PACK32
    )
}

pub(super) fn create_compute_pipeline(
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

pub(super) fn create_output_planes(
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

pub(super) fn create_2d_layer_view(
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

pub(super) fn create_host_buffer(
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

pub(super) fn image_barrier(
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
pub(super) fn image_barrier_mips(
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

pub(super) fn format_supports_mipmap_blit(ctx: &VulkanGpuContext, format: vk::Format) -> bool {
    let props = unsafe {
        ctx.instance()
            .get_physical_device_format_properties(ctx.physical_device(), format)
    };
    let required = vk::FormatFeatureFlags::BLIT_SRC
        | vk::FormatFeatureFlags::BLIT_DST
        | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
    props.optimal_tiling_features.contains(required)
}

pub(super) fn create_mip_bridge_texture(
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
