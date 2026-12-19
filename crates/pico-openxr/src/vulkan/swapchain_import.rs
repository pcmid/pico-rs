use std::ffi::c_void;
use std::mem::{transmute, zeroed};
use std::os::unix::io::{AsRawFd, IntoRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};

use openxr_sys::Result as XrResult;
use openxr_sys::platform::{VkDevice, VkImage};
use pico_ipc::render::{ImportedGpuImageDesc, SwapchainBacking};

use super::instance_device::SessionVulkanContext;
use super::raw_ffi::{
    PfnVkAllocateMemory, PfnVkBindImageMemory, PfnVkCreateImage, PfnVkCreateSemaphore,
    PfnVkDestroyImage, PfnVkDestroySemaphore, PfnVkFreeMemory, PfnVkGetDeviceProcAddr,
    PfnVkGetImageMemoryRequirements, PfnVkGetMemoryFdPropertiesKHR,
    PfnVkGetPhysicalDeviceMemoryProperties, PfnVkImportSemaphoreFdKHR,
    VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
    VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT_KHR,
    VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT_KHR, VK_IMAGE_LAYOUT_UNDEFINED,
    VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT, VK_IMAGE_TILING_OPTIMAL, VK_IMAGE_TYPE_2D,
    VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT, VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT,
    VK_IMAGE_USAGE_SAMPLED_BIT, VK_IMAGE_USAGE_TRANSFER_DST_BIT, VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
    VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT, VK_SHARING_MODE_EXCLUSIVE,
    VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO, VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
    VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
    VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR, VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR,
    VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
    VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR, VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,
    VK_SUCCESS, VkDeviceMemory, VkExtent3D, VkExternalMemoryImageCreateInfo, VkImageCreateInfo,
    VkImageDrmFormatModifierExplicitCreateInfoEXT, VkImportMemoryFdInfoKHR,
    VkImportSemaphoreFdInfoKHR, VkMemoryAllocateInfo, VkMemoryDedicatedAllocateInfo,
    VkMemoryFdPropertiesKHR, VkMemoryRequirements, VkPhysicalDeviceMemoryProperties, VkSemaphore,
    VkSemaphoreCreateInfo, VkSubresourceLayout,
};

/// 指向已导入单张 Vulkan 图像的设备句柄与显存，销毁时由 `Drop` 精确释放。
pub(crate) struct VulkanImportedSlot {
    image: VkImage,
    memory: VkDeviceMemory,
}

pub(crate) struct VulkanImportDestroyFns {
    device: VkDevice,
    destroy_image: PfnVkDestroyImage,
    free_memory: PfnVkFreeMemory,
    destroy_semaphore: Option<PfnVkDestroySemaphore>,
}

// SAFETY: 函数指针与 Vulkan 设备句柄在销毁 Swapchain 时按 OpenXR 生命周期保证有效。
unsafe impl Send for VulkanImportDestroyFns {}
unsafe impl Sync for VulkanImportDestroyFns {}

static SYNTHETIC_IMAGE_HANDLE_GEN: AtomicU64 = AtomicU64::new(0x1000_0000);

fn next_synthetic_image_handle() -> VkImage {
    SYNTHETIC_IMAGE_HANDLE_GEN.fetch_add(1, Ordering::Relaxed)
}

/// Swapchain 图像后备托管枚举（严格单向服务端分配导入，零客户端导出分配）。
pub(crate) enum ImportedSwapchainBacking {
    /// `SwapchainBacking::MetadataOnly` 模式：纯元数据槽位（无 GPU FD）。
    MetadataOnly { handles: Vec<VkImage> },
    /// 无真实 Vulkan 导入表（如 `XR_MND_headless` 或 M1 无头模拟测试）时托管全部服务端下发 `OwnedFd`。
    ManagedFds {
        handles: Vec<VkImage>,
        _image_fds: Vec<OwnedFd>,
        _sync_semaphore_fd: Option<OwnedFd>,
    },
    /// 真实 Vulkan 外部内存 FD 与信号量 FD 导入结果（所有权已于 `VK_SUCCESS` 时移交驱动，销毁时释放 Vulkan 对象）。
    VulkanImported {
        slots: Vec<VulkanImportedSlot>,
        sync_semaphore: Option<VkSemaphore>,
        destroy_fns: VulkanImportDestroyFns,
    },
}

impl ImportedSwapchainBacking {
    pub fn image_handles(&self) -> Vec<VkImage> {
        match self {
            Self::MetadataOnly { handles } | Self::ManagedFds { handles, .. } => handles.clone(),
            Self::VulkanImported { slots, .. } => slots.iter().map(|s| s.image).collect(),
        }
    }
}

impl Drop for ImportedSwapchainBacking {
    fn drop(&mut self) {
        if let Self::VulkanImported {
            slots,
            sync_semaphore,
            destroy_fns,
        } = self
        {
            if let (Some(sem), Some(destroy_sem)) =
                (sync_semaphore.take(), destroy_fns.destroy_semaphore)
            {
                // SAFETY: 销毁此前导入成功的 `VkSemaphore`。
                unsafe { destroy_sem(destroy_fns.device, sem, ptr::null()) };
            }
            for slot in slots.drain(..) {
                if slot.image != 0 {
                    // SAFETY: 先销毁图像再释放显存，符合 Vulkan 生命周期约束。
                    unsafe {
                        (destroy_fns.destroy_image)(destroy_fns.device, slot.image, ptr::null())
                    };
                }
                if slot.memory != 0 {
                    // SAFETY: 释放已绑定并导入的 `VkDeviceMemory`（内部关闭由 Vulkan 接管的 FD）。
                    unsafe {
                        (destroy_fns.free_memory)(destroy_fns.device, slot.memory, ptr::null())
                    };
                }
            }
        }
    }
}

struct VulkanImportTable {
    get_phys_mem_props: PfnVkGetPhysicalDeviceMemoryProperties,
    create_image: PfnVkCreateImage,
    destroy_image: PfnVkDestroyImage,
    get_image_mem_reqs: PfnVkGetImageMemoryRequirements,
    get_memory_fd_properties: Option<PfnVkGetMemoryFdPropertiesKHR>,
    allocate_memory: PfnVkAllocateMemory,
    free_memory: PfnVkFreeMemory,
    bind_image_memory: PfnVkBindImageMemory,
    create_semaphore: Option<PfnVkCreateSemaphore>,
    destroy_semaphore: Option<PfnVkDestroySemaphore>,
    import_semaphore_fd: Option<PfnVkImportSemaphoreFdKHR>,
}

unsafe fn resolve_vulkan_import_table(ctx: &SessionVulkanContext) -> Option<VulkanImportTable> {
    let gipa = ctx.gipa?;
    let get_phys_mem_raw = unsafe {
        gipa(
            ctx.instance,
            c"vkGetPhysicalDeviceMemoryProperties".as_ptr(),
        )
    }?;
    let gdpa_raw = unsafe { gipa(ctx.instance, c"vkGetDeviceProcAddr".as_ptr()) }?;
    // SAFETY: `vkGetDeviceProcAddr` C ABI 签名固定。
    let gdpa: PfnVkGetDeviceProcAddr = unsafe { transmute(gdpa_raw) };

    let create_image_raw = unsafe { gdpa(ctx.device, c"vkCreateImage".as_ptr()) }?;
    let destroy_image_raw = unsafe { gdpa(ctx.device, c"vkDestroyImage".as_ptr()) }?;
    let get_reqs_raw = unsafe { gdpa(ctx.device, c"vkGetImageMemoryRequirements".as_ptr()) }?;
    let get_fd_props =
        unsafe { gdpa(ctx.device, c"vkGetMemoryFdPropertiesKHR".as_ptr()) }.map(|f| unsafe {
            transmute::<unsafe extern "system" fn(), PfnVkGetMemoryFdPropertiesKHR>(f)
        });
    let alloc_mem_raw = unsafe { gdpa(ctx.device, c"vkAllocateMemory".as_ptr()) }?;
    let free_mem_raw = unsafe { gdpa(ctx.device, c"vkFreeMemory".as_ptr()) }?;
    let bind_mem_raw = unsafe { gdpa(ctx.device, c"vkBindImageMemory".as_ptr()) }?;

    let create_sem = unsafe { gdpa(ctx.device, c"vkCreateSemaphore".as_ptr()) }
        .map(|f| unsafe { transmute::<unsafe extern "system" fn(), PfnVkCreateSemaphore>(f) });
    let destroy_sem = unsafe { gdpa(ctx.device, c"vkDestroySemaphore".as_ptr()) }
        .map(|f| unsafe { transmute::<unsafe extern "system" fn(), PfnVkDestroySemaphore>(f) });
    let import_sem = unsafe { gdpa(ctx.device, c"vkImportSemaphoreFdKHR".as_ptr()) }
        .map(|f| unsafe { transmute::<unsafe extern "system" fn(), PfnVkImportSemaphoreFdKHR>(f) });

    Some(VulkanImportTable {
        get_phys_mem_props: unsafe {
            transmute::<unsafe extern "system" fn(), PfnVkGetPhysicalDeviceMemoryProperties>(
                get_phys_mem_raw,
            )
        },
        create_image: unsafe {
            transmute::<unsafe extern "system" fn(), PfnVkCreateImage>(create_image_raw)
        },
        destroy_image: unsafe {
            transmute::<unsafe extern "system" fn(), PfnVkDestroyImage>(destroy_image_raw)
        },
        get_image_mem_reqs: unsafe {
            transmute::<unsafe extern "system" fn(), PfnVkGetImageMemoryRequirements>(get_reqs_raw)
        },
        get_memory_fd_properties: get_fd_props,
        allocate_memory: unsafe {
            transmute::<unsafe extern "system" fn(), PfnVkAllocateMemory>(alloc_mem_raw)
        },
        free_memory: unsafe {
            transmute::<unsafe extern "system" fn(), PfnVkFreeMemory>(free_mem_raw)
        },
        bind_image_memory: unsafe {
            transmute::<unsafe extern "system" fn(), PfnVkBindImageMemory>(bind_mem_raw)
        },
        create_semaphore: create_sem,
        destroy_semaphore: destroy_sem,
        import_semaphore_fd: import_sem,
    })
}

fn map_xr_usage_to_vk_usage(xr_usage_flags: u64, format: u32) -> u32 {
    let mut vk_usage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT
        | VK_IMAGE_USAGE_TRANSFER_DST_BIT
        | VK_IMAGE_USAGE_SAMPLED_BIT;
    let is_depth = matches!(format, 126 | 129 | 130);
    if is_depth || (xr_usage_flags & 0x02) != 0 {
        vk_usage |= VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT;
    } else {
        vk_usage |= VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    }
    vk_usage
}

fn find_memory_type_index(
    mem_props: &VkPhysicalDeviceMemoryProperties,
    type_bits: u32,
) -> Option<u32> {
    let count = (mem_props.memory_type_count as usize).min(32);
    for (idx, mem_type) in mem_props.memory_types.iter().enumerate().take(count) {
        if (type_bits & (1u32 << idx)) != 0
            && (mem_type.property_flags & VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT) != 0
        {
            return Some(idx as u32);
        }
    }
    for idx in 0..count {
        if (type_bits & (1u32 << idx)) != 0 {
            return Some(idx as u32);
        }
    }
    None
}

/// 根据服务端返回的 `SwapchainBacking` 与经 `SCM_RIGHTS` 收到的 `OwnedFd`，完成单向导入或托管。
///
/// 无论成功还是中途报错，保证所有收到的 `OwnedFd` 要么在 `VK_SUCCESS` 时移交 Vulkan 驱动、
/// 要么随错误/对象销毁被精确关闭一次，绝不泄漏或重复关闭。
pub(crate) fn import_server_swapchain_backing(
    backing: &SwapchainBacking,
    mut fds: Vec<OwnedFd>,
    array_size: u32,
    sample_count: u32,
    usage_flags: u64,
    vk_ctx: Option<&SessionVulkanContext>,
) -> Result<ImportedSwapchainBacking, XrResult> {
    match backing {
        SwapchainBacking::MetadataOnly { slot_count } => {
            if *slot_count == 0 || !fds.is_empty() {
                // `fds` 随作用域自动 Drop 关闭。
                return Err(XrResult::ERROR_RUNTIME_FAILURE);
            }
            let handles = (0..*slot_count)
                .map(|_| next_synthetic_image_handle())
                .collect();
            Ok(ImportedSwapchainBacking::MetadataOnly { handles })
        }
        SwapchainBacking::ImportedGpuImages {
            images,
            has_sync_semaphore,
        } => {
            let expected_fds = images.len() + usize::from(*has_sync_semaphore);
            if images.is_empty() || fds.len() != expected_fds {
                // `fds` 随作用域自动 Drop 关闭，零泄漏。
                return Err(XrResult::ERROR_RUNTIME_FAILURE);
            }
            let sync_sem_fd = if *has_sync_semaphore { fds.pop() } else { None };
            let image_fds = fds;

            if let Some(ctx) = vk_ctx
                && let Some(tbl) = unsafe { resolve_vulkan_import_table(ctx) }
            {
                return unsafe {
                    import_into_vulkan_device(
                        ctx,
                        &tbl,
                        images,
                        image_fds,
                        sync_sem_fd,
                        array_size,
                        sample_count,
                        usage_flags,
                    )
                };
            }

            // 无真实 Vulkan 导入函数（例如 `XR_MND_headless` 或 M1 无头元数据模拟测试）：
            // 由 Swapchain 独占托管全部收到的 `OwnedFd`，销毁时 100% 自动关闭。
            let handles = (0..images.len())
                .map(|_| next_synthetic_image_handle())
                .collect();
            Ok(ImportedSwapchainBacking::ManagedFds {
                handles,
                _image_fds: image_fds,
                _sync_semaphore_fd: sync_sem_fd,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn import_into_vulkan_device(
    ctx: &SessionVulkanContext,
    tbl: &VulkanImportTable,
    images: &[ImportedGpuImageDesc],
    image_fds: Vec<OwnedFd>,
    sync_sem_fd: Option<OwnedFd>,
    array_size: u32,
    sample_count: u32,
    usage_flags: u64,
) -> Result<ImportedSwapchainBacking, XrResult> {
    let mut mem_props: VkPhysicalDeviceMemoryProperties = unsafe { zeroed() };
    unsafe { (tbl.get_phys_mem_props)(ctx.physical_device, &raw mut mem_props) };

    let mut result = ImportedSwapchainBacking::VulkanImported {
        slots: Vec::with_capacity(images.len()),
        sync_semaphore: None,
        destroy_fns: VulkanImportDestroyFns {
            device: ctx.device,
            destroy_image: tbl.destroy_image,
            free_memory: tbl.free_memory,
            destroy_semaphore: tbl.destroy_semaphore,
        },
    };

    let effective_array_layers = array_size.max(1);
    let effective_samples = sample_count.max(1);

    for (desc, fd) in images.iter().zip(image_fds) {
        // Vulkan VK_EXT_image_drm_format_modifier 禁止多重采样 (samples > 1) 与 DRM modifier tiling 混用，
        // 多重采样场景统一采用 VK_IMAGE_TILING_OPTIMAL + OPAQUE_FD。
        let use_drm_modifier = desc.drm_format_modifier.is_some() && effective_samples == 1;
        let handle_type = if use_drm_modifier {
            VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT
        } else {
            VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT_KHR
        };

        let array_pitch = if effective_array_layers > 1 {
            u64::from(desc.row_pitch).saturating_mul(u64::from(desc.height))
        } else {
            0
        };
        if use_drm_modifier && effective_array_layers > 1 && array_pitch == 0 {
            return Err(XrResult::ERROR_RUNTIME_FAILURE);
        }

        // Vulkan 规范 VUID-VkImageDrmFormatModifierExplicitCreateInfoEXT-size-02267：
        // 显式指定 DRM format modifier 平面布局时 `size` 必须为 0。
        let plane_layout = VkSubresourceLayout {
            offset: 0,
            size: 0,
            row_pitch: u64::from(desc.row_pitch),
            array_pitch,
            depth_pitch: 0,
        };
        let drm_info = if use_drm_modifier {
            desc.drm_format_modifier
                .map(|modifier| VkImageDrmFormatModifierExplicitCreateInfoEXT {
                    s_type: VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
                    p_next: ptr::null(),
                    drm_format_modifier: modifier,
                    drm_format_modifier_plane_count: 1,
                    p_plane_layouts: &raw const plane_layout,
                })
        } else {
            None
        };

        let ext_mem_info = VkExternalMemoryImageCreateInfo {
            s_type: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
            p_next: drm_info
                .as_ref()
                .map_or(ptr::null(), |d| ptr::from_ref(d).cast::<c_void>()),
            handle_types: handle_type,
        };

        let img_ci = VkImageCreateInfo {
            s_type: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            p_next: (&raw const ext_mem_info).cast::<c_void>(),
            flags: 0,
            image_type: VK_IMAGE_TYPE_2D,
            format: desc.format,
            extent: VkExtent3D {
                width: desc.width,
                height: desc.height,
                depth: 1,
            },
            mip_levels: 1,
            array_layers: effective_array_layers,
            samples: effective_samples,
            tiling: if drm_info.is_some() {
                VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT
            } else {
                VK_IMAGE_TILING_OPTIMAL
            },
            usage: map_xr_usage_to_vk_usage(usage_flags, desc.format),
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            p_queue_family_indices: ptr::null(),
            initial_layout: VK_IMAGE_LAYOUT_UNDEFINED,
        };

        let mut vk_image: VkImage = 0;
        if unsafe {
            (tbl.create_image)(
                ctx.device,
                &raw const img_ci,
                ptr::null(),
                &raw mut vk_image,
            )
        } != VK_SUCCESS
            || vk_image == 0
        {
            return Err(XrResult::ERROR_RUNTIME_FAILURE);
        }

        let mut reqs = VkMemoryRequirements::default();
        unsafe { (tbl.get_image_mem_reqs)(ctx.device, vk_image, &raw mut reqs) };

        let mut effective_type_bits = reqs.memory_type_bits;
        if handle_type == VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT
            && let Some(get_fd_props) = tbl.get_memory_fd_properties
        {
            let mut fd_props = VkMemoryFdPropertiesKHR {
                s_type: VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR,
                p_next: ptr::null_mut(),
                memory_type_bits: 0,
            };
            let props_res =
                unsafe { get_fd_props(ctx.device, handle_type, fd.as_raw_fd(), &raw mut fd_props) };
            if props_res != VK_SUCCESS {
                unsafe { (tbl.destroy_image)(ctx.device, vk_image, ptr::null()) };
                return Err(XrResult::ERROR_RUNTIME_FAILURE);
            }
            effective_type_bits &= fd_props.memory_type_bits;
        }

        let Some(mem_type_idx) = find_memory_type_index(&mem_props, effective_type_bits) else {
            unsafe { (tbl.destroy_image)(ctx.device, vk_image, ptr::null()) };
            return Err(XrResult::ERROR_RUNTIME_FAILURE);
        };

        // 链尾附带 VkMemoryDedicatedAllocateInfo 适配真实跨厂商 GPU 外部显存导入，
        // 同时保持 VkImportMemoryFdInfoKHR 位于 alloc_info.p_next 首位以兼容现有模拟单测。
        let dedicated_alloc_info = VkMemoryDedicatedAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
            p_next: ptr::null(),
            image: vk_image,
            buffer: 0,
        };
        let import_fd_info = VkImportMemoryFdInfoKHR {
            s_type: VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR,
            p_next: (&raw const dedicated_alloc_info).cast::<c_void>(),
            handle_type,
            fd: fd.as_raw_fd(),
        };
        let alloc_info = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: (&raw const import_fd_info).cast::<c_void>(),
            allocation_size: reqs.size.max(desc.memory_size),
            memory_type_index: mem_type_idx,
        };

        let mut vk_mem: VkDeviceMemory = 0;
        let alloc_res = unsafe {
            (tbl.allocate_memory)(
                ctx.device,
                &raw const alloc_info,
                ptr::null(),
                &raw mut vk_mem,
            )
        };
        if alloc_res != VK_SUCCESS || vk_mem == 0 {
            // 导入失败时 Vulkan 不接管 FD，`fd` 随作用域自动关闭。
            unsafe { (tbl.destroy_image)(ctx.device, vk_image, ptr::null()) };
            return Err(XrResult::ERROR_RUNTIME_FAILURE);
        }
        // Vulkan 规范：`vkAllocateMemory` 成功导入外部 FD 后驱动接管该 FD 所有权，客户端禁止再关闭。
        let _transferred_raw_fd = fd.into_raw_fd();

        if unsafe { (tbl.bind_image_memory)(ctx.device, vk_image, vk_mem, 0) } != VK_SUCCESS {
            unsafe {
                (tbl.destroy_image)(ctx.device, vk_image, ptr::null());
                (tbl.free_memory)(ctx.device, vk_mem, ptr::null());
            }
            return Err(XrResult::ERROR_RUNTIME_FAILURE);
        }

        if let ImportedSwapchainBacking::VulkanImported { slots, .. } = &mut result {
            slots.push(VulkanImportedSlot {
                image: vk_image,
                memory: vk_mem,
            });
        }
    }

    if let Some(sem_fd) = sync_sem_fd {
        let (Some(create_sem), Some(import_sem), Some(destroy_sem)) = (
            tbl.create_semaphore,
            tbl.import_semaphore_fd,
            tbl.destroy_semaphore,
        ) else {
            // `sem_fd` 与已导入 `result` 均随作用域自动清理。
            return Err(XrResult::ERROR_RUNTIME_FAILURE);
        };
        let sem_ci = VkSemaphoreCreateInfo {
            s_type: VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
        };
        let mut vk_sem: VkSemaphore = 0;
        if unsafe { create_sem(ctx.device, &raw const sem_ci, ptr::null(), &raw mut vk_sem) }
            != VK_SUCCESS
            || vk_sem == 0
        {
            return Err(XrResult::ERROR_RUNTIME_FAILURE);
        }
        let import_sem_info = VkImportSemaphoreFdInfoKHR {
            s_type: VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR,
            p_next: ptr::null(),
            semaphore: vk_sem,
            flags: 0,
            handle_type: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT_KHR,
            fd: sem_fd.as_raw_fd(),
        };
        if unsafe { import_sem(ctx.device, &raw const import_sem_info) } != VK_SUCCESS {
            unsafe { destroy_sem(ctx.device, vk_sem, ptr::null()) };
            // 导入失败，`sem_fd` 仍归客户端并自动 Drop 关闭。
            return Err(XrResult::ERROR_RUNTIME_FAILURE);
        }
        let _transferred_sem_fd = sem_fd.into_raw_fd();
        if let ImportedSwapchainBacking::VulkanImported { sync_semaphore, .. } = &mut result {
            *sync_semaphore = Some(vk_sem);
        }
    }

    Ok(result)
}
