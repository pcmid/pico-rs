use std::ptr;

use ash::vk;

use super::types::{DirectStorageProbeInfo, OwnedVkImage, VideoEncoderError};
use crate::gpu_vulkan::VulkanGpuContext;
use crate::preprocess::PreprocessOutputFormat;

pub(super) fn query_matching_video_format(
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DirectStorageImagePlan {
    pub(super) format: vk::Format,
    pub(super) tiling: vk::ImageTiling,
    pub(super) create_flags: vk::ImageCreateFlags,
    pub(super) usage: vk::ImageUsageFlags,
}

/// 严格依据 `VUID-VkImageCreateInfo-pNext-06811` 检查驱动返回的 `VkVideoFormatPropertiesKHR`，
/// 决定是否允许创建 `VIDEO_ENCODE_SRC_KHR | STORAGE` 直写源图并构造仅含驱动声明支持位的创建标志。
pub(super) fn resolve_direct_storage_image_plan(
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
pub(super) fn try_create_direct_storage_src_image(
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
pub(super) fn create_video_image(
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

pub(super) fn create_bitstream_buffer(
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
