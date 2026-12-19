use std::fmt;
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::Arc;

use ash::vk;
use pico_ipc::render::{ImportedGpuImageDesc, SwapchainBacking};

use super::context::{GpuVulkanError, VulkanGpuContext};
use super::helpers::create_2d_layer_image_views;

impl VulkanGpuContext {
    /// 供 Wayland 零拷贝抓屏分配带指定 DRM format/modifier 候选列表的可导出 DMA-BUF `VkImage`。
    pub fn allocate_exportable_dmabuf_image(
        self: &Arc<Self>,
        width: u32,
        height: u32,
        vk_format: vk::Format,
        allowed_modifiers: &[u64],
    ) -> Result<ExportedDmaBufImage, GpuVulkanError> {
        let ext_mem_fd = self.ext_mem_fd.as_ref().ok_or_else(|| {
            GpuVulkanError::Unsupported(
                "physical device does not enable VK_KHR_external_memory_fd".to_owned(),
            )
        })?;
        let usage = vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::COLOR_ATTACHMENT;

        let filter = if allowed_modifiers.is_empty() {
            None
        } else {
            Some(allowed_modifiers)
        };
        let mut candidates = self.query_exportable_dmabuf_modifiers(vk_format, usage, filter);
        if candidates.is_empty() && filter.is_some() {
            // 部分合成器仅通告 LINEAR (0) 或未限定修饰符，尝试按无过滤再交集一次
            let all_gpu_mods = self.query_exportable_dmabuf_modifiers(vk_format, usage, None);
            candidates = all_gpu_mods
                .into_iter()
                .filter(|m| allowed_modifiers.contains(m))
                .collect();
        }
        if candidates.is_empty() {
            return Err(GpuVulkanError::Unsupported(format!(
                "no common single-plane DMA-BUF modifier between GPU and compositor for format {vk_format:?}"
            )));
        }
        let slot = self.allocate_single_dmabuf_slot(
            ext_mem_fd,
            width,
            height,
            vk_format.as_raw() as u32,
            vk_format,
            usage,
            &candidates,
        )?;
        let modifier = slot.desc.drm_format_modifier.unwrap_or(0);
        let view = match slot.layer_views.into_iter().next() {
            Some(v) => v,
            None => match create_2d_layer_image_views(&self.device, slot.image, vk_format, 1) {
                Ok(mut views) => views.remove(0),
                Err(err) => {
                    unsafe {
                        self.device.destroy_image(slot.image, None);
                        self.device.free_memory(slot.memory, None);
                    }
                    return Err(err);
                }
            },
        };
        Ok(ExportedDmaBufImage {
            ctx: Arc::clone(self),
            image: slot.image,
            memory: slot.memory,
            view,
            fd: slot.fd,
            width,
            height,
            vk_format,
            modifier,
            row_pitch: slot.desc.row_pitch,
            offset: slot.plane_offset,
            memory_size: slot.desc.memory_size,
        })
    }

    /// 导入外部 `DMA-BUF` FD（如 PipeWire `SPA_DATA_DmaBuf` 桌面帧）为只读采样的 `VkImage`。
    #[allow(clippy::too_many_arguments)]
    pub fn import_dmabuf_image(
        self: &Arc<Self>,
        dmabuf_fd: OwnedFd,
        width: u32,
        height: u32,
        vk_format: vk::Format,
        modifier: u64,
        row_pitch: u32,
        offset: u32,
    ) -> Result<ImportedExternalVkImage, GpuVulkanError> {
        let ext_mem_fd = self.ext_mem_fd.as_ref().ok_or_else(|| {
            GpuVulkanError::Unsupported(
                "physical device does not enable VK_KHR_external_memory_fd".to_owned(),
            )
        })?;
        let plane_layout = vk::SubresourceLayout {
            offset: u64::from(offset),
            size: 0,
            row_pitch: u64::from(row_pitch),
            array_pitch: 0,
            depth_pitch: 0,
        };
        let layouts = [plane_layout];
        let mut drm_explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&layouts);
        let mut ext_img_ci = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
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
            .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_img_ci)
            .push_next(&mut drm_explicit);

        let image = unsafe { self.device.create_image(&img_ci, None) }.map_err(|result| {
            GpuVulkanError::VkCall {
                op: "vkCreateImage(import DMA-BUF)",
                result,
            }
        })?;

        let reqs = unsafe { self.device.get_image_memory_requirements(image) };
        let mut fd_props = vk::MemoryFdPropertiesKHR::default();
        if let Err(result) = unsafe {
            ext_mem_fd.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                dmabuf_fd.as_raw_fd(),
                &mut fd_props,
            )
        } {
            unsafe {
                self.device.destroy_image(image, None);
            }
            return Err(GpuVulkanError::VkCall {
                op: "vkGetMemoryFdPropertiesKHR",
                result,
            });
        }

        let effective_bits = reqs.memory_type_bits & fd_props.memory_type_bits;
        let Some(mem_type_index) = self
            .find_memory_type_index(effective_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| {
                self.find_memory_type_index(effective_bits, vk::MemoryPropertyFlags::empty())
            })
        else {
            unsafe {
                self.device.destroy_image(image, None);
            }
            return Err(GpuVulkanError::Unsupported(
                "empty memory type intersection for DMA-BUF import".to_owned(),
            ));
        };

        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut import_fd = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(dmabuf_fd.as_raw_fd());
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_type_index)
            .push_next(&mut import_fd)
            .push_next(&mut dedicated);

        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(m) => {
                // `vkAllocateMemory` 成功导入后驱动接管 FD 所有权
                let _ = dmabuf_fd.into_raw_fd();
                m
            }
            Err(result) => {
                unsafe {
                    self.device.destroy_image(image, None);
                }
                return Err(GpuVulkanError::VkCall {
                    op: "vkAllocateMemory(import DMA-BUF)",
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
                op: "vkBindImageMemory(import DMA-BUF)",
                result,
            });
        }

        let view = match create_2d_layer_image_views(&self.device, image, vk_format, 1) {
            Ok(mut views) => views.remove(0),
            Err(err) => {
                unsafe {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(memory, None);
                }
                return Err(err);
            }
        };

        Ok(ImportedExternalVkImage {
            ctx: Arc::clone(self),
            image,
            memory,
            view,
            width,
            height,
            vk_format,
        })
    }

    /// 通过 `VK_KHR_external_semaphore_fd` 将客户端经 `SCM_RIGHTS` 发来的 `SYNC_FD` 导入为临时二值 `VkSemaphore`。
    ///
    /// - 成功后驱动接管 `sync_fd` 所有权，调用方须在 GPU 队列 wait 提交完成后销毁该 `VkSemaphore`；
    /// - 失败时 `sync_fd` 随作用域自动关闭，零 FD 泄漏。
    pub fn import_sync_fd_semaphore(
        &self,
        sync_fd: OwnedFd,
    ) -> Result<vk::Semaphore, GpuVulkanError> {
        let ext_sem_fd = self.ext_sem_fd.as_ref().ok_or_else(|| {
            GpuVulkanError::Unsupported(
                "physical device does not enable VK_KHR_external_semaphore_fd".to_owned(),
            )
        })?;
        let sem_ci = vk::SemaphoreCreateInfo::default();
        let semaphore =
            unsafe { self.device.create_semaphore(&sem_ci, None) }.map_err(|result| {
                GpuVulkanError::VkCall {
                    op: "vkCreateSemaphore(SYNC_FD import)",
                    result,
                }
            })?;

        let import_info = vk::ImportSemaphoreFdInfoKHR::default()
            .semaphore(semaphore)
            .flags(vk::SemaphoreImportFlags::TEMPORARY)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
            .fd(sync_fd.as_raw_fd());

        match unsafe { ext_sem_fd.import_semaphore_fd(&import_info) } {
            Ok(()) => {
                // Vulkan 规范：导入成功后驱动接管 `sync_fd` 所有权。
                let _ = sync_fd.into_raw_fd();
                Ok(semaphore)
            }
            Err(result) => {
                unsafe {
                    self.device.destroy_semaphore(semaphore, None);
                }
                Err(GpuVulkanError::VkCall {
                    op: "vkImportSemaphoreFdKHR(SYNC_FD)",
                    result,
                })
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapchainExportKind {
    DmaBuf { modifier: u64 },
    OpaqueFd,
}

pub struct VulkanSwapchainSlot {
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    pub layer_views: Vec<vk::ImageView>,
    pub fd: OwnedFd,
    pub desc: ImportedGpuImageDesc,
    pub plane_offset: u32,
    pub export_kind: SwapchainExportKind,
}

impl fmt::Debug for VulkanSwapchainSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanSwapchainSlot")
            .field("desc", &self.desc)
            .field("export_kind", &self.export_kind)
            .finish()
    }
}

/// 服务端独占持有的跨厂商 3 槽 Vulkan Swapchain 图像集合（`Drop` 时自动释放全部 `VkImage`/`VkDeviceMemory` 与 FD）。
pub struct VulkanSwapchainImages {
    pub(super) ctx: Arc<VulkanGpuContext>,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub array_size: u32,
    pub sample_count: u32,
    pub export_kind: SwapchainExportKind,
    pub(super) slots: Vec<VulkanSwapchainSlot>,
}

impl fmt::Debug for VulkanSwapchainImages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanSwapchainImages")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .field("array_size", &self.array_size)
            .field("sample_count", &self.sample_count)
            .field("export_kind", &self.export_kind)
            .field("slot_count", &self.slots.len())
            .finish()
    }
}

impl VulkanSwapchainImages {
    pub fn context(&self) -> &Arc<VulkanGpuContext> {
        &self.ctx
    }

    pub fn slots(&self) -> &[VulkanSwapchainSlot] {
        &self.slots
    }

    pub fn slot_image(&self, slot_index: u32) -> Option<vk::Image> {
        self.slots.get(slot_index as usize).map(|s| s.image)
    }

    pub fn slot_image_view(&self, slot_index: u32, array_layer: u32) -> Option<vk::ImageView> {
        self.slots
            .get(slot_index as usize)
            .and_then(|s| s.layer_views.get(array_layer as usize))
            .copied()
    }

    pub fn to_wire_backing(&self) -> SwapchainBacking {
        SwapchainBacking::ImportedGpuImages {
            images: self.slots.iter().map(|s| s.desc.clone()).collect(),
            has_sync_semaphore: false,
        }
    }

    /// 复制所有槽位 FD（带 `O_CLOEXEC`）用于经 `SCM_RIGHTS` 下发给 `pico-openxr` 客户端导入。
    pub fn dup_client_fds(&self) -> Result<Vec<OwnedFd>, std::io::Error> {
        let mut out = Vec::with_capacity(self.slots.len());
        for slot in &self.slots {
            let dup_raw = unsafe { libc::fcntl(slot.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if dup_raw < 0 {
                return Err(std::io::Error::last_os_error());
            }
            out.push(unsafe { OwnedFd::from_raw_fd(dup_raw) });
        }
        Ok(out)
    }
}

impl Drop for VulkanSwapchainImages {
    fn drop(&mut self) {
        let dev = self.ctx.device();
        for slot in &self.slots {
            unsafe {
                for &view in &slot.layer_views {
                    dev.destroy_image_view(view, None);
                }
                dev.destroy_image(slot.image, None);
                dev.free_memory(slot.memory, None);
            }
        }
    }
}

/// 供 Wayland 零拷贝抓屏使用的单张可导出 DMA-BUF `VkImage`（`Drop` 自动释放视图、显存与 FD）。
pub struct ExportedDmaBufImage {
    ctx: Arc<VulkanGpuContext>,
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub fd: OwnedFd,
    pub width: u32,
    pub height: u32,
    pub vk_format: vk::Format,
    pub modifier: u64,
    pub row_pitch: u32,
    pub offset: u32,
    pub memory_size: u64,
}

impl ExportedDmaBufImage {
    pub fn context(&self) -> &Arc<VulkanGpuContext> {
        &self.ctx
    }

    pub fn dup_dmabuf_fd(&self) -> Result<OwnedFd, std::io::Error> {
        let dup_raw = unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(dup_raw) })
    }
}

impl Drop for ExportedDmaBufImage {
    fn drop(&mut self) {
        let dev = self.ctx.device();
        unsafe {
            dev.destroy_image_view(self.view, None);
            dev.destroy_image(self.image, None);
            dev.free_memory(self.memory, None);
        }
    }
}

/// 从外部 DMA-BUF 导入的 `VkImage`（如 PipeWire `SPA_DATA_DmaBuf` 帧）。
pub struct ImportedExternalVkImage {
    ctx: Arc<VulkanGpuContext>,
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub width: u32,
    pub height: u32,
    pub vk_format: vk::Format,
}

impl Drop for ImportedExternalVkImage {
    fn drop(&mut self) {
        let dev = self.ctx.device();
        unsafe {
            dev.destroy_image_view(self.view, None);
            dev.destroy_image(self.image, None);
            dev.free_memory(self.memory, None);
        }
    }
}
