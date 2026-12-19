use std::collections::HashSet;
use std::ffi::{CStr, c_char, c_void};
use std::mem::{transmute, zeroed};
use std::ptr;

use openxr_sys::platform::{
    VkAllocationCallbacks, VkDevice, VkDeviceCreateInfo, VkGetInstanceProcAddr, VkInstance,
    VkInstanceCreateInfo, VkPhysicalDevice, VkResult,
};
use openxr_sys::{GraphicsBindingVulkanKHR, Result as XrResult};

use super::raw_ffi::{
    PfnVkCreateDevice, PfnVkCreateInstance, PfnVkEnumerateDeviceExtensionProperties,
    PfnVkEnumeratePhysicalDevices, PfnVkGetPhysicalDeviceProperties2,
    REQUIRED_VK_DEVICE_EXTENSIONS, REQUIRED_VK_INSTANCE_EXTENSIONS, VK_MAX_EXTENSION_NAME_SIZE,
    VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU, VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
    VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES,
    VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, VK_SUCCESS, VkDeviceCreateInfoRaw,
    VkExtensionPropertiesRaw, VkInstanceCreateInfoRaw, VkPhysicalDeviceIDProperties,
    VkPhysicalDeviceProperties2Buf,
};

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
