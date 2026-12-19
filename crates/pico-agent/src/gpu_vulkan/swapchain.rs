use std::os::unix::io::{FromRawFd, OwnedFd};
use std::sync::Arc;

use ash::vk;
use pico_ipc::render::ImportedGpuImageDesc;

use super::context::{GpuVulkanError, VulkanGpuContext};
use super::external_memory::{SwapchainExportKind, VulkanSwapchainImages, VulkanSwapchainSlot};
use super::helpers::{
    create_2d_layer_image_views, map_xr_usage_to_vk_usage, sample_count_to_vk_flags,
};

impl VulkanGpuContext {
    /// 跨厂商查找指定格式和用途支持的单平面 DRM Format Modifier 列表（用于 OpenXR DMA-BUF 导出与 Wayland 抓屏缓冲分配）。
    pub fn query_exportable_dmabuf_modifiers(
        &self,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
        preferred_modifiers: Option<&[u64]>,
    ) -> Vec<u64> {
        if !self.supports_dma_buf_modifier() {
            return Vec::new();
        }
        let mut mod_list_count = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut fmt_props2 = vk::FormatProperties2::default().push_next(&mut mod_list_count);
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical_device,
                format,
                &mut fmt_props2,
            );
        }
        let count = mod_list_count.drm_format_modifier_count as usize;
        if count == 0 {
            return Vec::new();
        }
        let mut props_vec = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut props_vec);
        let mut fmt_props2_fill = vk::FormatProperties2::default().push_next(&mut mod_list);
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical_device,
                format,
                &mut fmt_props2_fill,
            );
        }

        let mut required_features = vk::FormatFeatureFlags::SAMPLED_IMAGE
            | vk::FormatFeatureFlags::TRANSFER_SRC
            | vk::FormatFeatureFlags::TRANSFER_DST;
        if usage.contains(vk::ImageUsageFlags::COLOR_ATTACHMENT) {
            required_features |= vk::FormatFeatureFlags::COLOR_ATTACHMENT;
        }
        if usage.contains(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT) {
            required_features |= vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT;
        }

        let mut candidates = Vec::new();
        for prop in &props_vec {
            if prop.drm_format_modifier_plane_count != 1 {
                continue;
            }
            if !prop
                .drm_format_modifier_tiling_features
                .contains(required_features)
            {
                continue;
            }
            let modifier = prop.drm_format_modifier;
            if let Some(allowed) = preferred_modifiers
                && !allowed.contains(&modifier)
            {
                continue;
            }

            // 验证该 modifier 在 DMA_BUF 外部内存下同时支持 EXPORTABLE 与 IMPORTABLE
            let mut ext_fmt = vk::PhysicalDeviceExternalImageFormatInfo::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut mod_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                .drm_format_modifier(modifier)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let img_fmt_info = vk::PhysicalDeviceImageFormatInfo2::default()
                .format(format)
                .ty(vk::ImageType::TYPE_2D)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(usage)
                .push_next(&mut ext_fmt)
                .push_next(&mut mod_info);

            let mut ext_out = vk::ExternalImageFormatProperties::default();
            let mut out_props = vk::ImageFormatProperties2::default().push_next(&mut ext_out);
            let rc = unsafe {
                self.instance.get_physical_device_image_format_properties2(
                    self.physical_device,
                    &img_fmt_info,
                    &mut out_props,
                )
            };
            if rc.is_ok() {
                let features = ext_out.external_memory_properties.external_memory_features;
                if features.contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
                    && features.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
                {
                    candidates.push(modifier);
                }
            }
        }
        candidates
    }

    /// 跨厂商查询指定格式支持单平面 DMA-BUF 零拷贝导入采样（`SAMPLED | TRANSFER_SRC` + `IMPORTABLE`）的
    /// DRM Format Modifier 列表（供 Tier 3 PipeWire `SPA_FORMAT_VIDEO_modifier` 协商使用）。
    pub fn query_importable_dmabuf_modifiers(&self, format: vk::Format) -> Vec<u64> {
        if !self.supports_dma_buf_modifier() {
            return Vec::new();
        }
        let mut mod_list_count = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut fmt_props2 = vk::FormatProperties2::default().push_next(&mut mod_list_count);
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical_device,
                format,
                &mut fmt_props2,
            );
        }
        let count = mod_list_count.drm_format_modifier_count as usize;
        if count == 0 {
            return Vec::new();
        }
        let mut props_vec = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut props_vec);
        let mut fmt_props2_fill = vk::FormatProperties2::default().push_next(&mut mod_list);
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical_device,
                format,
                &mut fmt_props2_fill,
            );
        }

        let usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC;
        let required_features =
            vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::TRANSFER_SRC;

        let mut candidates = Vec::new();
        for prop in &props_vec {
            if prop.drm_format_modifier_plane_count != 1 {
                continue;
            }
            if !prop
                .drm_format_modifier_tiling_features
                .contains(required_features)
            {
                continue;
            }
            let modifier = prop.drm_format_modifier;
            let mut ext_fmt = vk::PhysicalDeviceExternalImageFormatInfo::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut mod_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                .drm_format_modifier(modifier)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let img_fmt_info = vk::PhysicalDeviceImageFormatInfo2::default()
                .format(format)
                .ty(vk::ImageType::TYPE_2D)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(usage)
                .push_next(&mut ext_fmt)
                .push_next(&mut mod_info);

            let mut ext_out = vk::ExternalImageFormatProperties::default();
            let mut out_props = vk::ImageFormatProperties2::default().push_next(&mut ext_out);
            let rc = unsafe {
                self.instance.get_physical_device_image_format_properties2(
                    self.physical_device,
                    &img_fmt_info,
                    &mut out_props,
                )
            };
            if rc.is_ok()
                && ext_out
                    .external_memory_properties
                    .external_memory_features
                    .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
            {
                candidates.push(modifier);
            }
        }
        candidates
    }

    /// 服务端单向分配跨厂商 OpenXR 3 槽（或指定槽位数）Vulkan Swapchain。
    ///
    /// - `sample_count == 1 && array_size == 1` 且物理设备/格式支持 DRM Modifier 时：
    ///   使用 `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT` + `DMA_BUF_BIT_EXT` 导出；
    /// - MSAA (`sample_count > 1`)、多图层 (`array_size > 1`) 或不支持 DRM Modifier 时：
    ///   自动回退 `VK_IMAGE_TILING_OPTIMAL` + `OPAQUE_FD_BIT_KHR`。
    #[allow(clippy::too_many_arguments)]
    pub fn allocate_swapchain(
        self: &Arc<Self>,
        width: u32,
        height: u32,
        format: u32,
        array_size: u32,
        sample_count: u32,
        usage_flags: u64,
        slot_count: u32,
    ) -> Result<VulkanSwapchainImages, GpuVulkanError> {
        if width == 0 || height == 0 || array_size == 0 || sample_count == 0 || slot_count == 0 {
            return Err(GpuVulkanError::Unsupported(format!(
                "invalid swapchain dimensions or parameters: {width}x{height} array={array_size} samples={sample_count} slots={slot_count}"
            )));
        }
        let ext_mem_fd = self.ext_mem_fd.as_ref().ok_or_else(|| {
            GpuVulkanError::Unsupported(
                "physical device does not enable VK_KHR_external_memory_fd".to_owned(),
            )
        })?;

        let vk_format = vk::Format::from_raw(format as i32);
        let vk_usage = map_xr_usage_to_vk_usage(usage_flags, format);
        let vk_samples = sample_count_to_vk_flags(sample_count)?;

        // 优先策略：单采样单图层且硬件支持单平面可导出 DRM Format Modifier -> DMA-BUF
        let drm_modifiers = if sample_count == 1 && array_size == 1 {
            self.query_exportable_dmabuf_modifiers(vk_format, vk_usage, None)
        } else {
            Vec::new()
        };

        struct PartialSlotsGuard<'a> {
            dev: &'a ash::Device,
            slots: Vec<VulkanSwapchainSlot>,
        }
        impl Drop for PartialSlotsGuard<'_> {
            fn drop(&mut self) {
                for slot in self.slots.drain(..).rev() {
                    // SAFETY: 半途失败时逆序释放已分配的 VkImageView、VkImage 与 VkDeviceMemory，OwnedFd 自动关闭。
                    unsafe {
                        for view in slot.layer_views {
                            self.dev.destroy_image_view(view, None);
                        }
                        self.dev.destroy_image(slot.image, None);
                        self.dev.free_memory(slot.memory, None);
                    }
                }
            }
        }

        let use_dmabuf = !drm_modifiers.is_empty();
        let mut guard = PartialSlotsGuard {
            dev: &self.device,
            slots: Vec::with_capacity(slot_count as usize),
        };

        for _ in 0..slot_count {
            let slot = if use_dmabuf {
                self.allocate_single_dmabuf_slot(
                    ext_mem_fd,
                    width,
                    height,
                    format,
                    vk_format,
                    vk_usage,
                    &drm_modifiers,
                )
                .or_else(|_| {
                    self.allocate_single_opaque_slot(
                        ext_mem_fd, width, height, format, vk_format, array_size, vk_samples,
                        vk_usage,
                    )
                })?
            } else {
                self.allocate_single_opaque_slot(
                    ext_mem_fd, width, height, format, vk_format, array_size, vk_samples, vk_usage,
                )?
            };
            guard.slots.push(slot);
        }

        let slots = std::mem::take(&mut guard.slots);
        let export_kind = slots
            .first()
            .map_or(SwapchainExportKind::OpaqueFd, |s| s.export_kind);

        Ok(VulkanSwapchainImages {
            ctx: Arc::clone(self),
            width,
            height,
            format,
            array_size,
            sample_count,
            export_kind,
            slots,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn allocate_single_dmabuf_slot(
        &self,
        ext_mem_fd: &ash::khr::external_memory_fd::Device,
        width: u32,
        height: u32,
        format_raw: u32,
        vk_format: vk::Format,
        vk_usage: vk::ImageUsageFlags,
        modifiers: &[u64],
    ) -> Result<VulkanSwapchainSlot, GpuVulkanError> {
        let ext_drm = self.ext_drm_modifier.as_ref().ok_or_else(|| {
            GpuVulkanError::Unsupported(
                "VK_EXT_image_drm_format_modifier is not enabled".to_owned(),
            )
        })?;
        let mut ext_img_ci = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut mod_list_ci =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(modifiers);
        let img_ci = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk_usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_img_ci)
            .push_next(&mut mod_list_ci);

        let image = unsafe { self.device.create_image(&img_ci, None) }.map_err(|result| {
            GpuVulkanError::VkCall {
                op: "vkCreateImage(DRM_MODIFIER)",
                result,
            }
        })?;

        let cleanup_img = |dev: &ash::Device, img: vk::Image| unsafe {
            dev.destroy_image(img, None);
        };

        let reqs = unsafe { self.device.get_image_memory_requirements(image) };
        let Some(mem_type_index) = self
            .find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| {
                self.find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
            })
        else {
            cleanup_img(&self.device, image);
            return Err(GpuVulkanError::Unsupported(
                "no compatible Vulkan memory type found for DMA-BUF image".to_owned(),
            ));
        };

        let mut export_ai = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut dedicated_ai = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_type_index)
            .push_next(&mut export_ai)
            .push_next(&mut dedicated_ai);

        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(m) => m,
            Err(result) => {
                cleanup_img(&self.device, image);
                return Err(GpuVulkanError::VkCall {
                    op: "vkAllocateMemory(DMA_BUF)",
                    result,
                });
            }
        };

        if let Err(result) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            cleanup_img(&self.device, image);
            unsafe {
                self.device.free_memory(memory, None);
            }
            return Err(GpuVulkanError::VkCall {
                op: "vkBindImageMemory(DMA_BUF)",
                result,
            });
        }

        let mut chosen_mod_props = vk::ImageDrmFormatModifierPropertiesEXT::default();
        if let Err(result) = unsafe {
            ext_drm.get_image_drm_format_modifier_properties(image, &mut chosen_mod_props)
        } {
            cleanup_img(&self.device, image);
            unsafe {
                self.device.free_memory(memory, None);
            }
            return Err(GpuVulkanError::VkCall {
                op: "vkGetImageDrmFormatModifierPropertiesEXT",
                result,
            });
        }

        let subres = vk::ImageSubresource {
            aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
            mip_level: 0,
            array_layer: 0,
        };
        let layout = unsafe { self.device.get_image_subresource_layout(image, subres) };
        let row_pitch = u32::try_from(layout.row_pitch).unwrap_or(width.saturating_mul(4));

        let get_fd_info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let raw_fd = match unsafe { ext_mem_fd.get_memory_fd(&get_fd_info) } {
            Ok(fd) if fd >= 0 => fd,
            Ok(_) => {
                cleanup_img(&self.device, image);
                unsafe {
                    self.device.free_memory(memory, None);
                }
                return Err(GpuVulkanError::Unsupported(
                    "vkGetMemoryFdKHR(DMA_BUF) returned negative FD".to_owned(),
                ));
            }
            Err(result) => {
                cleanup_img(&self.device, image);
                unsafe {
                    self.device.free_memory(memory, None);
                }
                return Err(GpuVulkanError::VkCall {
                    op: "vkGetMemoryFdKHR(DMA_BUF)",
                    result,
                });
            }
        };

        // SAFETY: `raw_fd >= 0` 刚由 Vulkan 驱动导出，所有权归本结构托管。
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let modifier = chosen_mod_props.drm_format_modifier;
        let layer_views = if !vk_usage.contains(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT) {
            match create_2d_layer_image_views(&self.device, image, vk_format, 1) {
                Ok(views) => views,
                Err(err) => {
                    cleanup_img(&self.device, image);
                    unsafe {
                        self.device.free_memory(memory, None);
                    }
                    return Err(err);
                }
            }
        } else {
            Vec::new()
        };

        Ok(VulkanSwapchainSlot {
            image,
            memory,
            layer_views,
            fd,
            desc: ImportedGpuImageDesc {
                width,
                height,
                format: format_raw,
                memory_size: reqs.size,
                row_pitch,
                drm_format_modifier: Some(modifier),
            },
            plane_offset: layout.offset as u32,
            export_kind: SwapchainExportKind::DmaBuf { modifier },
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn allocate_single_opaque_slot(
        &self,
        ext_mem_fd: &ash::khr::external_memory_fd::Device,
        width: u32,
        height: u32,
        format_raw: u32,
        vk_format: vk::Format,
        array_size: u32,
        vk_samples: vk::SampleCountFlags,
        vk_usage: vk::ImageUsageFlags,
    ) -> Result<VulkanSwapchainSlot, GpuVulkanError> {
        let mut ext_img_ci = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let img_ci = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(array_size)
            .samples(vk_samples)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk_usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_img_ci);

        let image = unsafe { self.device.create_image(&img_ci, None) }.map_err(|result| {
            GpuVulkanError::VkCall {
                op: "vkCreateImage(OPAQUE_FD)",
                result,
            }
        })?;

        let reqs = unsafe { self.device.get_image_memory_requirements(image) };
        let Some(mem_type_index) = self
            .find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| {
                self.find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
            })
        else {
            unsafe {
                self.device.destroy_image(image, None);
            }
            return Err(GpuVulkanError::Unsupported(
                "no compatible Vulkan memory type found for OPAQUE_FD image".to_owned(),
            ));
        };

        let mut export_ai = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let mut dedicated_ai = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_type_index)
            .push_next(&mut export_ai)
            .push_next(&mut dedicated_ai);

        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(m) => m,
            Err(result) => {
                unsafe {
                    self.device.destroy_image(image, None);
                }
                return Err(GpuVulkanError::VkCall {
                    op: "vkAllocateMemory(OPAQUE_FD)",
                    result,
                });
            }
        };

        if let Err(result) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            unsafe {
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
            }
            return Err(GpuVulkanError::VkCall {
                op: "vkBindImageMemory(OPAQUE_FD)",
                result,
            });
        }

        let get_fd_info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let raw_fd = match unsafe { ext_mem_fd.get_memory_fd(&get_fd_info) } {
            Ok(fd) if fd >= 0 => fd,
            Ok(_) => {
                unsafe {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(memory, None);
                }
                return Err(GpuVulkanError::Unsupported(
                    "vkGetMemoryFdKHR(OPAQUE_FD) returned negative FD".to_owned(),
                ));
            }
            Err(result) => {
                unsafe {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(memory, None);
                }
                return Err(GpuVulkanError::VkCall {
                    op: "vkGetMemoryFdKHR(OPAQUE_FD)",
                    result,
                });
            }
        };

        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let layer_views = if !vk_usage.contains(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT) {
            match create_2d_layer_image_views(&self.device, image, vk_format, array_size) {
                Ok(views) => views,
                Err(err) => {
                    unsafe {
                        self.device.destroy_image(image, None);
                        self.device.free_memory(memory, None);
                    }
                    return Err(err);
                }
            }
        } else {
            Vec::new()
        };
        Ok(VulkanSwapchainSlot {
            image,
            memory,
            layer_views,
            fd,
            desc: ImportedGpuImageDesc {
                width,
                height,
                format: format_raw,
                memory_size: reqs.size,
                row_pitch: width.saturating_mul(4),
                drm_format_modifier: None,
            },
            plane_offset: 0,
            export_kind: SwapchainExportKind::OpaqueFd,
        })
    }
}
