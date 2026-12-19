use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;

use openxr_sys::platform::{
    VkAllocationCallbacks, VkDevice, VkImage, VkInstance, VkPhysicalDevice, VkResult,
};
use openxr_sys::{GraphicsRequirementsVulkanKHR, Version};

// =============================================================================
// 跨厂商标准 Vulkan 外部显存 / 信号量扩展清单（与 docs/ARCHITECTURE.md 对齐）
// =============================================================================

pub const REQUIRED_VK_INSTANCE_EXTENSIONS: &[&CStr] = &[
    c"VK_KHR_get_physical_device_properties2",
    c"VK_KHR_external_memory_capabilities",
    c"VK_KHR_external_semaphore_capabilities",
];

pub const REQUIRED_VK_DEVICE_EXTENSIONS: &[&CStr] = &[
    c"VK_KHR_external_memory",
    c"VK_KHR_external_memory_fd",
    c"VK_EXT_external_memory_dma_buf",
    c"VK_EXT_image_drm_format_modifier",
    c"VK_KHR_external_semaphore",
    c"VK_KHR_external_semaphore_fd",
];

pub const REQUIRED_VK_INSTANCE_EXTENSIONS_STR: &str = "VK_KHR_get_physical_device_properties2 VK_KHR_external_memory_capabilities VK_KHR_external_semaphore_capabilities";

pub const REQUIRED_VK_DEVICE_EXTENSIONS_STR: &str = "VK_KHR_external_memory VK_KHR_external_memory_fd VK_EXT_external_memory_dma_buf VK_EXT_image_drm_format_modifier VK_KHR_external_semaphore VK_KHR_external_semaphore_fd";

pub fn default_vulkan_graphics_requirements() -> GraphicsRequirementsVulkanKHR {
    GraphicsRequirementsVulkanKHR {
        ty: GraphicsRequirementsVulkanKHR::TYPE,
        next: ptr::null_mut(),
        min_api_version_supported: Version::new(1, 1, 0),
        max_api_version_supported: Version::new(1, 4, 0xFFFF),
    }
}

// =============================================================================
// Vulkan C ABI 精简结构定义（逐字段对齐 /usr/include/vulkan/vulkan_core.h）
// =============================================================================

pub const VK_SUCCESS: VkResult = 0;

pub(super) const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: i32 = 1;
pub(super) const VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO: i32 = 3;
pub(super) const VK_STRUCTURE_TYPE_SUBMIT_INFO: i32 = 4;
pub(super) const VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO: i32 = 5;
pub(super) const VK_STRUCTURE_TYPE_FENCE_CREATE_INFO: i32 = 8;
pub(super) const VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO: i32 = 9;
pub(super) const VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO: i32 = 14;
pub(super) const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2: i32 = 1_000_059_001;
pub(super) const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES: i32 = 1_000_071_004;
pub(super) const VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO: i32 = 1_000_072_001;
pub(super) const VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR: i32 = 1_000_074_000;
pub(super) const VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR: i32 = 1_000_074_001;
pub(super) const VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO: i32 = 1_000_077_000;
pub(super) const VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR: i32 = 1_000_079_000;
pub(super) const VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR: i32 = 1_000_079_001;
pub(super) const VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO: i32 = 1_000_127_001;
pub(super) const VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT: i32 =
    1_000_158_004;

pub(super) const VK_IMAGE_TYPE_2D: i32 = 1;
pub(super) const VK_IMAGE_TILING_OPTIMAL: i32 = 0;
pub(super) const VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT: i32 = 1_000_158_000;
pub(super) const VK_SHARING_MODE_EXCLUSIVE: i32 = 0;
pub(super) const VK_IMAGE_LAYOUT_UNDEFINED: i32 = 0;
pub(super) const VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU: i32 = 2;

pub(super) const VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT_KHR: u32 = 0x0000_0001;
pub(super) const VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT: u32 = 0x0000_0200;
pub(super) const VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT_KHR: u32 = 0x0000_0001;
pub(super) const VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT_KHR: u32 = 0x0000_0010;
pub(super) const VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT: u32 = 0x0000_0001;

pub(super) const VK_IMAGE_USAGE_TRANSFER_SRC_BIT: u32 = 0x0000_0001;
pub(super) const VK_IMAGE_USAGE_TRANSFER_DST_BIT: u32 = 0x0000_0002;
pub(super) const VK_IMAGE_USAGE_SAMPLED_BIT: u32 = 0x0000_0004;
pub(super) const VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT: u32 = 0x0000_0010;
pub(super) const VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT: u32 = 0x0000_0020;

pub type VkDeviceMemory = u64;
pub type VkSemaphore = u64;
pub type VkFence = u64;
pub type VkBuffer = u64;
pub type VkQueue = *const c_void;
pub type VkDeviceSize = u64;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkInstanceCreateInfoRaw {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub p_application_info: *const c_void,
    pub enabled_layer_count: u32,
    pub pp_enabled_layer_names: *const *const c_char,
    pub enabled_extension_count: u32,
    pub pp_enabled_extension_names: *const *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkDeviceCreateInfoRaw {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub queue_create_info_count: u32,
    pub p_queue_create_infos: *const c_void,
    pub enabled_layer_count: u32,
    pub pp_enabled_layer_names: *const *const c_char,
    pub enabled_extension_count: u32,
    pub pp_enabled_extension_names: *const *const c_char,
    pub p_enabled_features: *const c_void,
}

pub(super) const VK_MAX_EXTENSION_NAME_SIZE: usize = 256;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkExtensionPropertiesRaw {
    pub extension_name: [c_char; VK_MAX_EXTENSION_NAME_SIZE],
    pub spec_version: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct VkExtent3D {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) depth: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkImageCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) image_type: i32,
    pub(super) format: u32,
    pub(super) extent: VkExtent3D,
    pub(super) mip_levels: u32,
    pub(super) array_layers: u32,
    pub(super) samples: u32,
    pub(super) tiling: i32,
    pub(super) usage: u32,
    pub(super) sharing_mode: i32,
    pub(super) queue_family_index_count: u32,
    pub(super) p_queue_family_indices: *const u32,
    pub(super) initial_layout: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkExternalMemoryImageCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) handle_types: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkSubresourceLayout {
    pub(super) offset: VkDeviceSize,
    pub(super) size: VkDeviceSize,
    pub(super) row_pitch: VkDeviceSize,
    pub(super) array_pitch: VkDeviceSize,
    pub(super) depth_pitch: VkDeviceSize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkImageDrmFormatModifierExplicitCreateInfoEXT {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) drm_format_modifier: u64,
    pub(super) drm_format_modifier_plane_count: u32,
    pub(super) p_plane_layouts: *const VkSubresourceLayout,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct VkMemoryRequirements {
    pub(super) size: VkDeviceSize,
    pub(super) alignment: VkDeviceSize,
    pub(super) memory_type_bits: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkMemoryAllocateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) allocation_size: VkDeviceSize,
    pub(super) memory_type_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkImportMemoryFdInfoKHR {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) handle_type: u32,
    pub(super) fd: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkMemoryFdPropertiesKHR {
    pub(super) s_type: i32,
    pub(super) p_next: *mut c_void,
    pub(super) memory_type_bits: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkMemoryDedicatedAllocateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) image: VkImage,
    pub(super) buffer: VkBuffer,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkFenceCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkSemaphoreCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkExportSemaphoreCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) handle_types: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkImportSemaphoreFdInfoKHR {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) semaphore: VkSemaphore,
    pub(super) flags: u32,
    pub(super) handle_type: u32,
    pub(super) fd: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkSemaphoreGetFdInfoKHR {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) semaphore: VkSemaphore,
    pub(super) handle_type: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkSubmitInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) wait_semaphore_count: u32,
    pub(super) p_wait_semaphores: *const VkSemaphore,
    pub(super) p_wait_dst_stage_mask: *const u32,
    pub(super) command_buffer_count: u32,
    pub(super) p_command_buffers: *const *const c_void,
    pub(super) signal_semaphore_count: u32,
    pub(super) p_signal_semaphores: *const VkSemaphore,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkMemoryType {
    pub(super) property_flags: u32,
    pub(super) heap_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkMemoryHeap {
    pub(super) size: VkDeviceSize,
    pub(super) flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkPhysicalDeviceMemoryProperties {
    pub(super) memory_type_count: u32,
    pub(super) memory_types: [VkMemoryType; 32],
    pub(super) memory_heap_count: u32,
    pub(super) memory_heaps: [VkMemoryHeap; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkPhysicalDeviceIDProperties {
    pub(super) s_type: i32,
    pub(super) p_next: *mut c_void,
    pub(super) device_uuid: [u8; 16],
    pub(super) driver_uuid: [u8; 16],
    pub(super) device_luid: [u8; 8],
    pub(super) device_node_mask: u32,
    pub(super) device_luid_valid: u32,
}

/// 足够容纳 `VkPhysicalDeviceProperties`（824 字节，8 字节对齐）的 C ABI 布局缓冲。
#[repr(C)]
pub(super) struct VkPhysicalDeviceProperties2Buf {
    pub(super) s_type: i32,
    pub(super) p_next: *mut c_void,
    pub(super) api_version: u32,
    pub(super) driver_version: u32,
    pub(super) vendor_id: u32,
    pub(super) device_id: u32,
    pub(super) device_type: i32,
    pub(super) _rest: [u64; 256],
}

pub(super) type PfnVkCreateInstance = unsafe extern "system" fn(
    *const VkInstanceCreateInfoRaw,
    *const VkAllocationCallbacks,
    *mut VkInstance,
) -> VkResult;

pub(super) type PfnVkCreateDevice = unsafe extern "system" fn(
    VkPhysicalDevice,
    *const VkDeviceCreateInfoRaw,
    *const VkAllocationCallbacks,
    *mut VkDevice,
) -> VkResult;

pub(super) type PfnVkEnumeratePhysicalDevices =
    unsafe extern "system" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> VkResult;

pub(super) type PfnVkEnumerateDeviceExtensionProperties = unsafe extern "system" fn(
    VkPhysicalDevice,
    *const c_char,
    *mut u32,
    *mut VkExtensionPropertiesRaw,
) -> VkResult;

pub(super) type PfnVkGetPhysicalDeviceProperties2 =
    unsafe extern "system" fn(VkPhysicalDevice, *mut VkPhysicalDeviceProperties2Buf);

pub(super) type PfnVkGetPhysicalDeviceMemoryProperties =
    unsafe extern "system" fn(VkPhysicalDevice, *mut VkPhysicalDeviceMemoryProperties);

pub(super) type PfnVkGetDeviceProcAddr =
    unsafe extern "system" fn(VkDevice, *const c_char) -> Option<unsafe extern "system" fn()>;

pub(super) type PfnVkCreateImage = unsafe extern "system" fn(
    VkDevice,
    *const VkImageCreateInfo,
    *const VkAllocationCallbacks,
    *mut VkImage,
) -> VkResult;

pub(super) type PfnVkDestroyImage =
    unsafe extern "system" fn(VkDevice, VkImage, *const VkAllocationCallbacks);

pub(super) type PfnVkGetImageMemoryRequirements =
    unsafe extern "system" fn(VkDevice, VkImage, *mut VkMemoryRequirements);

pub(super) type PfnVkAllocateMemory = unsafe extern "system" fn(
    VkDevice,
    *const VkMemoryAllocateInfo,
    *const VkAllocationCallbacks,
    *mut VkDeviceMemory,
) -> VkResult;

pub(super) type PfnVkFreeMemory =
    unsafe extern "system" fn(VkDevice, VkDeviceMemory, *const VkAllocationCallbacks);

pub(super) type PfnVkBindImageMemory =
    unsafe extern "system" fn(VkDevice, VkImage, VkDeviceMemory, VkDeviceSize) -> VkResult;

pub(super) type PfnVkCreateSemaphore = unsafe extern "system" fn(
    VkDevice,
    *const VkSemaphoreCreateInfo,
    *const VkAllocationCallbacks,
    *mut VkSemaphore,
) -> VkResult;

pub(super) type PfnVkDestroySemaphore =
    unsafe extern "system" fn(VkDevice, VkSemaphore, *const VkAllocationCallbacks);

pub(super) type PfnVkImportSemaphoreFdKHR =
    unsafe extern "system" fn(VkDevice, *const VkImportSemaphoreFdInfoKHR) -> VkResult;

pub(super) type PfnVkGetSemaphoreFdKHR =
    unsafe extern "system" fn(VkDevice, *const VkSemaphoreGetFdInfoKHR, *mut c_int) -> VkResult;

pub(super) type PfnVkGetDeviceQueue = unsafe extern "system" fn(VkDevice, u32, u32, *mut VkQueue);

pub(super) type PfnVkQueueSubmit =
    unsafe extern "system" fn(VkQueue, u32, *const VkSubmitInfo, VkFence) -> VkResult;

pub(super) type PfnVkCreateFence = unsafe extern "system" fn(
    VkDevice,
    *const VkFenceCreateInfo,
    *const VkAllocationCallbacks,
    *mut VkFence,
) -> VkResult;

pub(super) type PfnVkDestroyFence =
    unsafe extern "system" fn(VkDevice, VkFence, *const VkAllocationCallbacks);

pub(super) type PfnVkResetFences =
    unsafe extern "system" fn(VkDevice, u32, *const VkFence) -> VkResult;

pub(super) type PfnVkWaitForFences =
    unsafe extern "system" fn(VkDevice, u32, *const VkFence, u32, u64) -> VkResult;

pub(super) type PfnVkGetMemoryFdPropertiesKHR =
    unsafe extern "system" fn(VkDevice, u32, c_int, *mut VkMemoryFdPropertiesKHR) -> VkResult;
