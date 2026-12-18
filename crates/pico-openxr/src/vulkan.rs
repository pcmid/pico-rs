//! `XR_KHR_vulkan_enable` / `XR_KHR_vulkan_enable2` 扩展注入、Vulkan 设备查询与服务端单向 FD 导入。
//!
//! 架构硬红线：
//! - 仅从 `pico-agent` 服务端接收经 `SCM_RIGHTS` 下发的图像/信号量 FD 并导入；
//! - 绝不包含任何客户端本地分配再导出（`VkExportMemoryAllocateInfo` / `vkGetMemoryFdKHR`）代码；
//! - 任何导入失败或销毁时确保 100% 关闭所有 FD 且零重复关闭（仅在 Vulkan 导入返回 `VK_SUCCESS` 后移交 FD 所有权）。

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::{transmute, zeroed};
use std::os::unix::io::{AsRawFd, IntoRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use openxr_sys::platform::{
    VkAllocationCallbacks, VkDevice, VkDeviceCreateInfo, VkGetInstanceProcAddr, VkImage,
    VkInstance, VkInstanceCreateInfo, VkPhysicalDevice, VkResult,
};
use openxr_sys::{
    GraphicsBindingVulkanKHR, GraphicsRequirementsVulkanKHR, Result as XrResult, Version,
};
use pico_ipc::render::{ImportedGpuImageDesc, SwapchainBacking};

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

const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: i32 = 1;
const VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO: i32 = 3;
const VK_STRUCTURE_TYPE_SUBMIT_INFO: i32 = 4;
const VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO: i32 = 5;
const VK_STRUCTURE_TYPE_FENCE_CREATE_INFO: i32 = 8;
const VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO: i32 = 9;
const VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO: i32 = 14;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2: i32 = 1_000_059_001;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES: i32 = 1_000_071_004;
const VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO: i32 = 1_000_072_001;
const VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR: i32 = 1_000_074_000;
const VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR: i32 = 1_000_074_001;
const VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO: i32 = 1_000_077_000;
const VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR: i32 = 1_000_079_000;
const VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR: i32 = 1_000_079_001;
const VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO: i32 = 1_000_127_001;
const VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT: i32 = 1_000_158_004;

const VK_IMAGE_TYPE_2D: i32 = 1;
const VK_IMAGE_TILING_OPTIMAL: i32 = 0;
const VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT: i32 = 1_000_158_000;
const VK_SHARING_MODE_EXCLUSIVE: i32 = 0;
const VK_IMAGE_LAYOUT_UNDEFINED: i32 = 0;
const VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU: i32 = 2;

const VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT_KHR: u32 = 0x0000_0001;
const VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT: u32 = 0x0000_0200;
const VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT_KHR: u32 = 0x0000_0001;
const VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT_KHR: u32 = 0x0000_0010;
const VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT: u32 = 0x0000_0001;

const VK_IMAGE_USAGE_TRANSFER_SRC_BIT: u32 = 0x0000_0001;
const VK_IMAGE_USAGE_TRANSFER_DST_BIT: u32 = 0x0000_0002;
const VK_IMAGE_USAGE_SAMPLED_BIT: u32 = 0x0000_0004;
const VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT: u32 = 0x0000_0010;
const VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT: u32 = 0x0000_0020;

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

const VK_MAX_EXTENSION_NAME_SIZE: usize = 256;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkExtensionPropertiesRaw {
    pub extension_name: [c_char; VK_MAX_EXTENSION_NAME_SIZE],
    pub spec_version: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VkExtent3D {
    width: u32,
    height: u32,
    depth: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkImageCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    image_type: i32,
    format: u32,
    extent: VkExtent3D,
    mip_levels: u32,
    array_layers: u32,
    samples: u32,
    tiling: i32,
    usage: u32,
    sharing_mode: i32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
    initial_layout: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkExternalMemoryImageCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    handle_types: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkSubresourceLayout {
    offset: VkDeviceSize,
    size: VkDeviceSize,
    row_pitch: VkDeviceSize,
    array_pitch: VkDeviceSize,
    depth_pitch: VkDeviceSize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkImageDrmFormatModifierExplicitCreateInfoEXT {
    s_type: i32,
    p_next: *const c_void,
    drm_format_modifier: u64,
    drm_format_modifier_plane_count: u32,
    p_plane_layouts: *const VkSubresourceLayout,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VkMemoryRequirements {
    size: VkDeviceSize,
    alignment: VkDeviceSize,
    memory_type_bits: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkMemoryAllocateInfo {
    s_type: i32,
    p_next: *const c_void,
    allocation_size: VkDeviceSize,
    memory_type_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkImportMemoryFdInfoKHR {
    s_type: i32,
    p_next: *const c_void,
    handle_type: u32,
    fd: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkMemoryFdPropertiesKHR {
    s_type: i32,
    p_next: *mut c_void,
    memory_type_bits: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkMemoryDedicatedAllocateInfo {
    s_type: i32,
    p_next: *const c_void,
    image: VkImage,
    buffer: VkBuffer,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkFenceCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkSemaphoreCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkExportSemaphoreCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    handle_types: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkImportSemaphoreFdInfoKHR {
    s_type: i32,
    p_next: *const c_void,
    semaphore: VkSemaphore,
    flags: u32,
    handle_type: u32,
    fd: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkSemaphoreGetFdInfoKHR {
    s_type: i32,
    p_next: *const c_void,
    semaphore: VkSemaphore,
    handle_type: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkSubmitInfo {
    s_type: i32,
    p_next: *const c_void,
    wait_semaphore_count: u32,
    p_wait_semaphores: *const VkSemaphore,
    p_wait_dst_stage_mask: *const u32,
    command_buffer_count: u32,
    p_command_buffers: *const *const c_void,
    signal_semaphore_count: u32,
    p_signal_semaphores: *const VkSemaphore,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkMemoryType {
    property_flags: u32,
    heap_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkMemoryHeap {
    size: VkDeviceSize,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkPhysicalDeviceMemoryProperties {
    memory_type_count: u32,
    memory_types: [VkMemoryType; 32],
    memory_heap_count: u32,
    memory_heaps: [VkMemoryHeap; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkPhysicalDeviceIDProperties {
    s_type: i32,
    p_next: *mut c_void,
    device_uuid: [u8; 16],
    driver_uuid: [u8; 16],
    device_luid: [u8; 8],
    device_node_mask: u32,
    device_luid_valid: u32,
}

/// 足够容纳 `VkPhysicalDeviceProperties`（824 字节，8 字节对齐）的 C ABI 布局缓冲。
#[repr(C)]
struct VkPhysicalDeviceProperties2Buf {
    s_type: i32,
    p_next: *mut c_void,
    api_version: u32,
    driver_version: u32,
    vendor_id: u32,
    device_id: u32,
    device_type: i32,
    _rest: [u64; 256],
}

type PfnVkCreateInstance = unsafe extern "system" fn(
    *const VkInstanceCreateInfoRaw,
    *const VkAllocationCallbacks,
    *mut VkInstance,
) -> VkResult;

type PfnVkCreateDevice = unsafe extern "system" fn(
    VkPhysicalDevice,
    *const VkDeviceCreateInfoRaw,
    *const VkAllocationCallbacks,
    *mut VkDevice,
) -> VkResult;

type PfnVkEnumeratePhysicalDevices =
    unsafe extern "system" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> VkResult;

type PfnVkEnumerateDeviceExtensionProperties = unsafe extern "system" fn(
    VkPhysicalDevice,
    *const c_char,
    *mut u32,
    *mut VkExtensionPropertiesRaw,
) -> VkResult;

type PfnVkGetPhysicalDeviceProperties2 =
    unsafe extern "system" fn(VkPhysicalDevice, *mut VkPhysicalDeviceProperties2Buf);

type PfnVkGetPhysicalDeviceMemoryProperties =
    unsafe extern "system" fn(VkPhysicalDevice, *mut VkPhysicalDeviceMemoryProperties);

type PfnVkGetDeviceProcAddr =
    unsafe extern "system" fn(VkDevice, *const c_char) -> Option<unsafe extern "system" fn()>;

type PfnVkCreateImage = unsafe extern "system" fn(
    VkDevice,
    *const VkImageCreateInfo,
    *const VkAllocationCallbacks,
    *mut VkImage,
) -> VkResult;

type PfnVkDestroyImage = unsafe extern "system" fn(VkDevice, VkImage, *const VkAllocationCallbacks);

type PfnVkGetImageMemoryRequirements =
    unsafe extern "system" fn(VkDevice, VkImage, *mut VkMemoryRequirements);

type PfnVkAllocateMemory = unsafe extern "system" fn(
    VkDevice,
    *const VkMemoryAllocateInfo,
    *const VkAllocationCallbacks,
    *mut VkDeviceMemory,
) -> VkResult;

type PfnVkFreeMemory =
    unsafe extern "system" fn(VkDevice, VkDeviceMemory, *const VkAllocationCallbacks);

type PfnVkBindImageMemory =
    unsafe extern "system" fn(VkDevice, VkImage, VkDeviceMemory, VkDeviceSize) -> VkResult;

type PfnVkCreateSemaphore = unsafe extern "system" fn(
    VkDevice,
    *const VkSemaphoreCreateInfo,
    *const VkAllocationCallbacks,
    *mut VkSemaphore,
) -> VkResult;

type PfnVkDestroySemaphore =
    unsafe extern "system" fn(VkDevice, VkSemaphore, *const VkAllocationCallbacks);

type PfnVkImportSemaphoreFdKHR =
    unsafe extern "system" fn(VkDevice, *const VkImportSemaphoreFdInfoKHR) -> VkResult;

type PfnVkGetSemaphoreFdKHR =
    unsafe extern "system" fn(VkDevice, *const VkSemaphoreGetFdInfoKHR, *mut c_int) -> VkResult;

type PfnVkGetDeviceQueue = unsafe extern "system" fn(VkDevice, u32, u32, *mut VkQueue);

type PfnVkQueueSubmit =
    unsafe extern "system" fn(VkQueue, u32, *const VkSubmitInfo, VkFence) -> VkResult;

type PfnVkCreateFence = unsafe extern "system" fn(
    VkDevice,
    *const VkFenceCreateInfo,
    *const VkAllocationCallbacks,
    *mut VkFence,
) -> VkResult;

type PfnVkDestroyFence = unsafe extern "system" fn(VkDevice, VkFence, *const VkAllocationCallbacks);

type PfnVkResetFences = unsafe extern "system" fn(VkDevice, u32, *const VkFence) -> VkResult;

type PfnVkWaitForFences =
    unsafe extern "system" fn(VkDevice, u32, *const VkFence, u32, u64) -> VkResult;

type PfnVkGetMemoryFdPropertiesKHR =
    unsafe extern "system" fn(VkDevice, u32, c_int, *mut VkMemoryFdPropertiesKHR) -> VkResult;

/// 动态加载的 `libvulkan.so.1` RAII 句柄（仅在 v1 路径未提供 `pfnGetInstanceProcAddr` 时按需加载）。
pub struct VulkanLibrary {
    handle: *mut c_void,
    pub gipa: VkGetInstanceProcAddr,
}

// SAFETY: `dlopen` 句柄与 `vkGetInstanceProcAddr` 函数指针跨线程只读安全。
unsafe impl Send for VulkanLibrary {}
unsafe impl Sync for VulkanLibrary {}

impl VulkanLibrary {
    pub fn open_system() -> Option<Self> {
        // SAFETY: 按标准 Linux SONAME 加载 Vulkan Loader。
        let handle = unsafe {
            libc::dlopen(
                c"libvulkan.so.1".as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            )
        };
        if handle.is_null() {
            return None;
        }
        // SAFETY: 查找标准导出符号 `vkGetInstanceProcAddr`。
        let sym = unsafe { libc::dlsym(handle, c"vkGetInstanceProcAddr".as_ptr()) };
        if sym.is_null() {
            unsafe {
                let _ = libc::dlclose(handle);
            }
            return None;
        }
        // SAFETY: 符号签名与 `VkGetInstanceProcAddr` 一致。
        let gipa: VkGetInstanceProcAddr = unsafe { transmute(sym) };
        Some(Self { handle, gipa })
    }
}

impl Drop for VulkanLibrary {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` 由 `dlopen` 成功返回且仅在此关闭一次。
            unsafe {
                let _ = libc::dlclose(self.handle);
            }
        }
    }
}

/// 将必需扩展去重合并到调用方传入的扩展列表末尾，绝不破坏调用方原有顺序或指针内容。
///
/// # Safety
/// 当 `count > 0` 时，`caller_ptrs` 必须指向 `count` 个有效的 NUL 结尾 C 字符串指针。
pub unsafe fn merge_vulkan_extensions(
    caller_ptrs: *const *const c_char,
    count: u32,
    required: &[&CStr],
) -> Result<Vec<*const c_char>, XrResult> {
    if count > 0 && (caller_ptrs.is_null() || !caller_ptrs.is_aligned()) {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    let mut merged: Vec<*const c_char> = Vec::with_capacity(count as usize + required.len());
    let mut seen: HashSet<Vec<u8>> = HashSet::new();

    for i in 0..(count as usize) {
        // SAFETY: 已校验非空且对齐，索引在 `0..count` 内。
        let ptr_i = unsafe { *caller_ptrs.add(i) };
        if ptr_i.is_null() {
            return Err(XrResult::ERROR_VALIDATION_FAILURE);
        }
        // SAFETY: 调用方保证元素指向 NUL 结尾扩展名。
        let bytes = unsafe { CStr::from_ptr(ptr_i) }.to_bytes().to_vec();
        if seen.insert(bytes) {
            merged.push(ptr_i);
        }
    }

    for &req in required {
        if seen.insert(req.to_bytes().to_vec()) {
            merged.push(req.as_ptr());
        }
    }

    Ok(merged)
}

/// `xrCreateVulkanInstanceKHR` 核心实现：浅拷贝调用方 `VkInstanceCreateInfo`（完整保留 `pNext` 与其他字段），
/// 注入去重后的外部显存/信号量实例扩展后调用 `vkCreateInstance`。
///
/// # Safety
/// `raw_create_info` 必须指向有效的 `VkInstanceCreateInfo`。
pub unsafe fn create_vulkan_instance_injected(
    gipa: VkGetInstanceProcAddr,
    raw_create_info: *const VkInstanceCreateInfo,
    allocator: *const VkAllocationCallbacks,
) -> Result<(VkInstance, VkResult), XrResult> {
    if raw_create_info.is_null() {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    let info_ptr = raw_create_info.cast::<VkInstanceCreateInfoRaw>();
    if !info_ptr.is_aligned() {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    // SAFETY: 已校验非空且对齐。
    let orig = unsafe { *info_ptr };
    if orig.s_type != VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }

    let merged_exts = unsafe {
        merge_vulkan_extensions(
            orig.pp_enabled_extension_names,
            orig.enabled_extension_count,
            REQUIRED_VK_INSTANCE_EXTENSIONS,
        )?
    };

    let patched = VkInstanceCreateInfoRaw {
        enabled_extension_count: merged_exts.len() as u32,
        pp_enabled_extension_names: if merged_exts.is_empty() {
            ptr::null()
        } else {
            merged_exts.as_ptr()
        },
        ..orig
    };

    let Some(raw_fn) = (unsafe { gipa(ptr::null(), c"vkCreateInstance".as_ptr()) }) else {
        return Err(XrResult::ERROR_RUNTIME_FAILURE);
    };
    // SAFETY: `vkCreateInstance` C ABI 签名固定。
    let vk_create_instance: PfnVkCreateInstance = unsafe { transmute(raw_fn) };

    let mut out_instance: VkInstance = ptr::null();
    let vk_res =
        unsafe { vk_create_instance(&raw const patched, allocator, &raw mut out_instance) };
    Ok((out_instance, vk_res))
}

/// `xrCreateVulkanDeviceKHR` 核心实现：浅拷贝调用方 `VkDeviceCreateInfo`（完整保留 `pNext` 与其他字段），
/// 注入去重后的外部显存/信号量设备扩展（以及设备实际支持的 DMA-BUF / DRM modifier 可选扩展）后调用 `vkCreateDevice`。
///
/// # Safety
/// `raw_create_info` 必须指向有效的 `VkDeviceCreateInfo`。
pub unsafe fn create_vulkan_device_injected(
    gipa: VkGetInstanceProcAddr,
    vk_instance: VkInstance,
    physical_device: VkPhysicalDevice,
    raw_create_info: *const VkDeviceCreateInfo,
    allocator: *const VkAllocationCallbacks,
) -> Result<(VkDevice, VkResult), XrResult> {
    if physical_device.is_null() || raw_create_info.is_null() {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    let info_ptr = raw_create_info.cast::<VkDeviceCreateInfoRaw>();
    if !info_ptr.is_aligned() {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    // SAFETY: 已校验非空且对齐。
    let orig = unsafe { *info_ptr };
    if orig.s_type != VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }

    let supported_exts =
        unsafe { query_supported_device_extensions(gipa, vk_instance, physical_device) };
    let extensions_to_inject: Vec<&CStr> = REQUIRED_VK_DEVICE_EXTENSIONS
        .iter()
        .copied()
        .filter(|ext| {
            let bytes = ext.to_bytes();
            let is_optional = bytes == b"VK_EXT_external_memory_dma_buf"
                || bytes == b"VK_EXT_image_drm_format_modifier";
            if !is_optional {
                return true;
            }
            match &supported_exts {
                Some(set) => set.contains(bytes),
                None => true,
            }
        })
        .collect();

    let merged_exts = unsafe {
        merge_vulkan_extensions(
            orig.pp_enabled_extension_names,
            orig.enabled_extension_count,
            &extensions_to_inject,
        )?
    };

    let patched = VkDeviceCreateInfoRaw {
        enabled_extension_count: merged_exts.len() as u32,
        pp_enabled_extension_names: if merged_exts.is_empty() {
            ptr::null()
        } else {
            merged_exts.as_ptr()
        },
        ..orig
    };

    let Some(raw_fn) = (unsafe { gipa(vk_instance, c"vkCreateDevice".as_ptr()) }) else {
        return Err(XrResult::ERROR_RUNTIME_FAILURE);
    };
    // SAFETY: `vkCreateDevice` C ABI 签名固定。
    let vk_create_device: PfnVkCreateDevice = unsafe { transmute(raw_fn) };

    let mut out_device: VkDevice = ptr::null();
    let vk_res = unsafe {
        vk_create_device(
            physical_device,
            &raw const patched,
            allocator,
            &raw mut out_device,
        )
    };
    Ok((out_device, vk_res))
}

unsafe fn query_supported_device_extensions(
    gipa: VkGetInstanceProcAddr,
    vk_instance: VkInstance,
    physical_device: VkPhysicalDevice,
) -> Option<HashSet<Vec<u8>>> {
    if vk_instance.is_null() || physical_device.is_null() {
        return None;
    }
    let raw_enum = unsafe {
        gipa(
            vk_instance,
            c"vkEnumerateDeviceExtensionProperties".as_ptr(),
        )
    }?;
    // SAFETY: `vkEnumerateDeviceExtensionProperties` C ABI 签名固定。
    let enum_exts: PfnVkEnumerateDeviceExtensionProperties = unsafe { transmute(raw_enum) };

    let mut count = 0u32;
    if unsafe {
        enum_exts(
            physical_device,
            ptr::null(),
            &raw mut count,
            ptr::null_mut(),
        )
    } != VK_SUCCESS
        || count == 0
    {
        return None;
    }
    let mut props = vec![
        VkExtensionPropertiesRaw {
            extension_name: [0; VK_MAX_EXTENSION_NAME_SIZE],
            spec_version: 0,
        };
        count as usize
    ];
    if unsafe {
        enum_exts(
            physical_device,
            ptr::null(),
            &raw mut count,
            props.as_mut_ptr(),
        )
    } != VK_SUCCESS
        || count == 0
    {
        return None;
    }
    props.truncate(count as usize);

    let mut set = HashSet::with_capacity(props.len());
    for p in &props {
        let raw_bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                p.extension_name.as_ptr().cast::<u8>(),
                p.extension_name.len(),
            )
        };
        let len = raw_bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(raw_bytes.len());
        if len > 0 {
            set.insert(raw_bytes[..len].to_vec());
        }
    }
    if set.is_empty() { None } else { Some(set) }
}

/// 在给定 `VkInstance` 上枚举物理设备，优先选择独立 GPU，并返回其 `deviceUUID`。
///
/// # Safety
/// `vk_instance` 必须由调用方保证有效。
pub unsafe fn select_vulkan_physical_device(
    gipa: VkGetInstanceProcAddr,
    vk_instance: VkInstance,
) -> Result<(VkPhysicalDevice, [u8; 16]), XrResult> {
    if vk_instance.is_null() {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    let Some(enum_raw) = (unsafe { gipa(vk_instance, c"vkEnumeratePhysicalDevices".as_ptr()) })
    else {
        return Err(XrResult::ERROR_RUNTIME_FAILURE);
    };
    // SAFETY: `vkEnumeratePhysicalDevices` C ABI 签名固定。
    let enum_fn: PfnVkEnumeratePhysicalDevices = unsafe { transmute(enum_raw) };

    let mut count = 0u32;
    if unsafe { enum_fn(vk_instance, &raw mut count, ptr::null_mut()) } != VK_SUCCESS || count == 0
    {
        return Err(XrResult::ERROR_RUNTIME_FAILURE);
    }
    let mut devices = vec![ptr::null(); count as usize];
    if unsafe { enum_fn(vk_instance, &raw mut count, devices.as_mut_ptr()) } != VK_SUCCESS
        || count == 0
    {
        return Err(XrResult::ERROR_RUNTIME_FAILURE);
    }
    devices.truncate(count as usize);

    let mut selected = devices[0];
    let mut selected_uuid = unsafe { query_physical_device_uuid(gipa, vk_instance, selected) };

    for &dev in &devices {
        if let Some((dev_type, uuid)) =
            unsafe { query_physical_device_type_and_uuid(gipa, vk_instance, dev) }
            && dev_type == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU
        {
            selected = dev;
            selected_uuid = uuid;
            break;
        }
    }

    Ok((selected, selected_uuid))
}

/// 查询物理设备的 `deviceUUID`；若驱动未暴露 `vkGetPhysicalDeviceProperties2`（如轻量模拟环境），回落为确定性非全零标识。
///
/// # Safety
/// `vk_instance` 与 `physical_device` 须为有效句柄（或模拟测试句柄）。
pub unsafe fn query_physical_device_uuid(
    gipa: VkGetInstanceProcAddr,
    vk_instance: VkInstance,
    physical_device: VkPhysicalDevice,
) -> [u8; 16] {
    if let Some((_, uuid)) =
        unsafe { query_physical_device_type_and_uuid(gipa, vk_instance, physical_device) }
    {
        return uuid;
    }
    let mut fallback = [0u8; 16];
    let addr = (physical_device as usize as u64).to_le_bytes();
    fallback[..8].copy_from_slice(&addr);
    fallback
}

unsafe fn query_physical_device_type_and_uuid(
    gipa: VkGetInstanceProcAddr,
    vk_instance: VkInstance,
    physical_device: VkPhysicalDevice,
) -> Option<(i32, [u8; 16])> {
    if vk_instance.is_null() || physical_device.is_null() {
        return None;
    }
    let raw_fn = unsafe { gipa(vk_instance, c"vkGetPhysicalDeviceProperties2".as_ptr()) }
        .or_else(|| unsafe { gipa(vk_instance, c"vkGetPhysicalDeviceProperties2KHR".as_ptr()) })?;
    // SAFETY: 签名对齐 `vkGetPhysicalDeviceProperties2`。
    let get_props2: PfnVkGetPhysicalDeviceProperties2 = unsafe { transmute(raw_fn) };

    let mut id_props: VkPhysicalDeviceIDProperties = unsafe { zeroed() };
    id_props.s_type = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES;

    let mut props2: VkPhysicalDeviceProperties2Buf = unsafe { zeroed() };
    props2.s_type = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
    props2.p_next = (&raw mut id_props).cast::<c_void>();

    unsafe { get_props2(physical_device, &raw mut props2) };
    Some((props2.device_type, id_props.device_uuid))
}

/// 已解析的会话 Vulkan 绑定上下文（用于服务端 FD 导入与销毁回收）。
#[derive(Clone, Copy)]
pub struct SessionVulkanContext {
    pub instance: VkInstance,
    pub physical_device: VkPhysicalDevice,
    pub device: VkDevice,
    pub queue_family_index: u32,
    pub queue_index: u32,
    pub gipa: Option<VkGetInstanceProcAddr>,
}

// SAFETY: Vulkan 句柄与函数指针在会话存活期内由宿主保活且只读访问。
unsafe impl Send for SessionVulkanContext {}
unsafe impl Sync for SessionVulkanContext {}

impl SessionVulkanContext {
    pub fn from_binding(
        binding: &GraphicsBindingVulkanKHR,
        gipa: Option<VkGetInstanceProcAddr>,
    ) -> Result<Self, XrResult> {
        if binding.instance.is_null()
            || binding.physical_device.is_null()
            || binding.device.is_null()
        {
            return Err(XrResult::ERROR_GRAPHICS_DEVICE_INVALID);
        }
        Ok(Self {
            instance: binding.instance,
            physical_device: binding.physical_device,
            device: binding.device,
            queue_family_index: binding.queue_family_index,
            queue_index: binding.queue_index,
            gipa,
        })
    }
}

const SYNC_FENCE_WAIT_TIMEOUT_NS: u64 = 2_000_000_000;

/// 进程级按 `VkQueue` 句柄细粒度互斥表：确保多会话/多线程共享同一 `VkQueue` 时在 `xrEndFrame` 内严格串行提交。
fn vk_queue_mutex(queue: VkQueue) -> Arc<Mutex<()>> {
    static TABLE: OnceLock<Mutex<HashMap<usize, Arc<Mutex<()>>>>> = OnceLock::new();
    let table = TABLE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = table.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(queue as usize)
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// 会话级每帧 `VkQueue SYNC_FD` 异步导出器（仅使用二值 `VkSemaphore` + 设备级 `VkFence`，不阻塞游戏线程、不强开 `timelineSemaphore`）。
///
/// 严格遵守 OpenXR `XR_KHR_vulkan_enable` / `XR_KHR_vulkan_enable2` 并发规范：
/// - **仅在 `xrEndFrame`** 中经进程级 `VkQueue` 互斥锁向 `self.queue` 提交信号量与槽位 `VkFence`；
/// - `xrDestroySession` / `xrDestroyInstance`（`Drop`）**绝不调用 `vkQueueWaitIdle` 触碰宿主 `VkQueue`**，
///   仅在 `VkDevice` 上对已提交过的私有 `VkFence` 执行 `vkWaitForFences` 后安全销毁信号量与栅栏。
pub struct SessionVulkanSync {
    device: VkDevice,
    queue: VkQueue,
    queue_lock: Arc<Mutex<()>>,
    semaphores: [VkSemaphore; 4],
    fences: [VkFence; 4],
    fence_submitted: [bool; 4],
    cursor: usize,
    queue_submit: PfnVkQueueSubmit,
    get_semaphore_fd: PfnVkGetSemaphoreFdKHR,
    destroy_semaphore: PfnVkDestroySemaphore,
    destroy_fence: Option<PfnVkDestroyFence>,
    reset_fences: Option<PfnVkResetFences>,
    wait_for_fences: Option<PfnVkWaitForFences>,
}

// SAFETY: `VkDevice`、`VkQueue`、`VkSemaphore` 与 `VkFence` 在 OpenXR 会话生命周期内由宿主应用保活，
// `VkQueue` 提交由进程级 `queue_lock` 串行化，析构仅在 `VkDevice` 上等待私有 `VkFence`。
unsafe impl Send for SessionVulkanSync {}
unsafe impl Sync for SessionVulkanSync {}

impl SessionVulkanSync {
    /// 当会话绑定了真实 Vulkan 设备且驱动暴露 `vkGetDeviceQueue` / `vkQueueSubmit` / `vkGetSemaphoreFdKHR` 时，
    /// 创建 4 组支持 `VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT` 导出的二值信号量与配套 `VkFence` 轮转使用。
    ///
    /// 无头或未实现上述导出函数的模拟环境优雅返回 `None`。
    ///
    /// # Safety
    /// `ctx` 必须包含有效的宿主 Vulkan 句柄与 `gipa`。
    pub unsafe fn try_init(ctx: &SessionVulkanContext) -> Option<Self> {
        let gipa = ctx.gipa?;
        let gdpa_raw = unsafe { gipa(ctx.instance, c"vkGetDeviceProcAddr".as_ptr()) }?;
        let gdpa: PfnVkGetDeviceProcAddr = unsafe { transmute(gdpa_raw) };

        let get_queue_raw = unsafe { gdpa(ctx.device, c"vkGetDeviceQueue".as_ptr()) }?;
        let create_sem_raw = unsafe { gdpa(ctx.device, c"vkCreateSemaphore".as_ptr()) }?;
        let destroy_sem_raw = unsafe { gdpa(ctx.device, c"vkDestroySemaphore".as_ptr()) }?;
        let queue_submit_raw = unsafe { gdpa(ctx.device, c"vkQueueSubmit".as_ptr()) }?;
        let get_sem_fd_raw = unsafe { gdpa(ctx.device, c"vkGetSemaphoreFdKHR".as_ptr()) }?;

        let create_fence_raw = unsafe { gdpa(ctx.device, c"vkCreateFence".as_ptr()) };
        let destroy_fence_raw = unsafe { gdpa(ctx.device, c"vkDestroyFence".as_ptr()) };
        let reset_fences_raw = unsafe { gdpa(ctx.device, c"vkResetFences".as_ptr()) };
        let wait_fences_raw = unsafe { gdpa(ctx.device, c"vkWaitForFences".as_ptr()) };

        let get_device_queue: PfnVkGetDeviceQueue = unsafe { transmute(get_queue_raw) };
        let create_semaphore: PfnVkCreateSemaphore = unsafe { transmute(create_sem_raw) };
        let destroy_semaphore: PfnVkDestroySemaphore = unsafe { transmute(destroy_sem_raw) };
        let queue_submit: PfnVkQueueSubmit = unsafe { transmute(queue_submit_raw) };
        let get_semaphore_fd: PfnVkGetSemaphoreFdKHR = unsafe { transmute(get_sem_fd_raw) };

        let create_fence: Option<PfnVkCreateFence> =
            create_fence_raw.map(|f| unsafe { transmute(f) });
        let destroy_fence: Option<PfnVkDestroyFence> =
            destroy_fence_raw.map(|f| unsafe { transmute(f) });
        let reset_fences: Option<PfnVkResetFences> =
            reset_fences_raw.map(|f| unsafe { transmute(f) });
        let wait_for_fences: Option<PfnVkWaitForFences> =
            wait_fences_raw.map(|f| unsafe { transmute(f) });

        let mut queue: VkQueue = ptr::null();
        unsafe {
            get_device_queue(
                ctx.device,
                ctx.queue_family_index,
                ctx.queue_index,
                &raw mut queue,
            );
        }
        if queue.is_null() {
            return None;
        }

        let export_info = VkExportSemaphoreCreateInfo {
            s_type: VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO,
            p_next: ptr::null(),
            handle_types: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT_KHR,
        };
        let sem_ci = VkSemaphoreCreateInfo {
            s_type: VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,
            p_next: (&raw const export_info).cast::<c_void>(),
            flags: 0,
        };

        let mut semaphores = [0u64; 4];
        for (idx, slot) in semaphores.iter_mut().enumerate() {
            let mut sem: VkSemaphore = 0;
            let rc = unsafe {
                create_semaphore(ctx.device, &raw const sem_ci, ptr::null(), &raw mut sem)
            };
            if rc != VK_SUCCESS || sem == 0 {
                for &prev in semaphores.iter().take(idx) {
                    if prev != 0 {
                        unsafe { destroy_semaphore(ctx.device, prev, ptr::null()) };
                    }
                }
                return None;
            }
            *slot = sem;
        }

        let mut fences = [0u64; 4];
        if let (Some(cf), Some(df), Some(_), Some(_)) =
            (create_fence, destroy_fence, reset_fences, wait_for_fences)
        {
            let fence_ci = VkFenceCreateInfo {
                s_type: VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
            };
            for (idx, f_slot) in fences.iter_mut().enumerate() {
                let mut f: VkFence = 0;
                let rc = unsafe { cf(ctx.device, &raw const fence_ci, ptr::null(), &raw mut f) };
                if rc != VK_SUCCESS || f == 0 {
                    for &prev_f in fences.iter().take(idx) {
                        if prev_f != 0 {
                            unsafe { df(ctx.device, prev_f, ptr::null()) };
                        }
                    }
                    fences = [0u64; 4];
                    break;
                }
                *f_slot = f;
            }
        }

        Some(Self {
            device: ctx.device,
            queue,
            queue_lock: vk_queue_mutex(queue),
            semaphores,
            fences,
            fence_submitted: [false; 4],
            cursor: 0,
            queue_submit,
            get_semaphore_fd,
            destroy_semaphore,
            destroy_fence,
            reset_fences,
            wait_for_fences,
        })
    }

    /// 在宿主绑定的 `VkQueue` 上异步提交二值信号量并立即导出 `SYNC_FD`（绝不调用 `vkQueueWaitIdle` / `vkDeviceWaitIdle`）。
    ///
    /// 按 Vulkan 规范：当队列工作已完成时 `vkGetSemaphoreFdKHR` 可能返回 `-1`（视为已就绪，无需附带 FD）。
    pub fn export_end_frame_sync_fd(&mut self) -> Result<Option<OwnedFd>, XrResult> {
        let idx = self.cursor;
        self.cursor = (self.cursor + 1) % self.semaphores.len();
        let sem = self.semaphores[idx];
        let fence = self.fences[idx];

        // 复用 4 帧前的槽位前，在 `VkDevice` 上确认前次提交批次已退休并复位私有栅栏（零 `VkQueue` 访问）。
        if fence != 0
            && self.fence_submitted[idx]
            && let (Some(wait_fn), Some(reset_fn)) = (self.wait_for_fences, self.reset_fences)
        {
            let wait_rc = unsafe {
                wait_fn(
                    self.device,
                    1,
                    &raw const fence,
                    1,
                    SYNC_FENCE_WAIT_TIMEOUT_NS,
                )
            };
            if wait_rc != VK_SUCCESS {
                return Err(XrResult::ERROR_RUNTIME_FAILURE);
            }
            let reset_rc = unsafe { reset_fn(self.device, 1, &raw const fence) };
            if reset_rc != VK_SUCCESS {
                return Err(XrResult::ERROR_RUNTIME_FAILURE);
            }
            self.fence_submitted[idx] = false;
        }

        let submit_info = VkSubmitInfo {
            s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
            p_next: ptr::null(),
            wait_semaphore_count: 0,
            p_wait_semaphores: ptr::null(),
            p_wait_dst_stage_mask: ptr::null(),
            command_buffer_count: 0,
            p_command_buffers: ptr::null(),
            signal_semaphore_count: 1,
            p_signal_semaphores: &raw const sem,
        };

        let submit_rc = {
            let _q_guard = self.queue_lock.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: 仅在 `xrEndFrame` 允许窗口内按进程级 `VkQueue` 锁串行异步插入 signal semaphore + fence。
            unsafe { (self.queue_submit)(self.queue, 1, &raw const submit_info, fence) }
        };
        if submit_rc != VK_SUCCESS {
            return Err(XrResult::ERROR_RUNTIME_FAILURE);
        }
        if fence != 0 {
            self.fence_submitted[idx] = true;
        }

        let get_fd_info = VkSemaphoreGetFdInfoKHR {
            s_type: VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR,
            p_next: ptr::null(),
            semaphore: sem,
            handle_type: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT_KHR,
        };
        let mut raw_fd: c_int = -1;
        // SAFETY: 按 Vulkan SYNC_FD copy transference 语义立即导出独立内核 sync_file FD 并复位信号量状态。
        let fd_rc = unsafe {
            (self.get_semaphore_fd)(self.device, &raw const get_fd_info, &raw mut raw_fd)
        };
        if fd_rc != VK_SUCCESS {
            return Err(XrResult::ERROR_RUNTIME_FAILURE);
        }

        if raw_fd >= 0 {
            // SAFETY: `raw_fd >= 0` 刚由 Vulkan 驱动成功导出，所有权归本函数返回并由调用方托管关闭。
            Ok(Some(unsafe {
                std::os::unix::io::FromRawFd::from_raw_fd(raw_fd)
            }))
        } else {
            Ok(None)
        }
    }
}

impl Drop for SessionVulkanSync {
    fn drop(&mut self) {
        let mut pending_fences = [0u64; 4];
        let mut pending_count = 0usize;
        for (i, &f) in self.fences.iter().enumerate() {
            if f != 0 && self.fence_submitted[i] {
                pending_fences[pending_count] = f;
                pending_count += 1;
            }
        }
        if pending_count > 0
            && let Some(wait_fn) = self.wait_for_fences
        {
            // SAFETY: 仅在 `VkDevice` 上等待本会话已提交的私有 `VkFence`，绝不在 `xrDestroySession`/`xrDestroyInstance`
            // 期间调用 `vkQueueWaitIdle` 触碰宿主仍在并发使用的 `VkQueue`。
            unsafe {
                let _ = wait_fn(
                    self.device,
                    pending_count as u32,
                    pending_fences.as_ptr(),
                    1,
                    SYNC_FENCE_WAIT_TIMEOUT_NS,
                );
            }
        }
        for &sem in &self.semaphores {
            if sem != 0 {
                // SAFETY: 本会话全部引用批次已通过私有栅栏确认完成，安全释放二值导出信号量。
                unsafe { (self.destroy_semaphore)(self.device, sem, ptr::null()) };
            }
        }
        if let Some(df) = self.destroy_fence {
            for &f in &self.fences {
                if f != 0 {
                    // SAFETY: 所有已提交栅栏已等待完成，安全释放栅栏。
                    unsafe { df(self.device, f, ptr::null()) };
                }
            }
        }
    }
}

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
