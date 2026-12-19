use std::ffi::{CStr, c_char, c_void};
use std::mem::transmute;
use std::ptr;
use std::sync::Mutex;

use openxr_sys::platform::{
    VkAllocationCallbacks, VkDevice, VkDeviceCreateInfo, VkInstance, VkInstanceCreateInfo,
    VkPhysicalDevice, VkResult,
};
use openxr_sys::{
    FormFactor, GraphicsBindingVulkanKHR, GraphicsRequirementsVulkanKHR, Handle,
    Result as XrResult, Session, SessionCreateFlags, SessionCreateInfo, SystemGetInfo, SystemId,
    Version, VulkanDeviceCreateFlagsKHR, VulkanDeviceCreateInfoKHR, VulkanGraphicsDeviceGetInfoKHR,
    VulkanInstanceCreateFlagsKHR, VulkanInstanceCreateInfoKHR, pfn,
};

use openxr_pico::vulkan::{
    REQUIRED_VK_DEVICE_EXTENSIONS, REQUIRED_VK_INSTANCE_EXTENSIONS, VK_SUCCESS,
    VkDeviceCreateInfoRaw, VkExtensionPropertiesRaw, VkInstanceCreateInfoRaw,
};

use crate::harness::*;

// =============================================================================
// 5. XR_KHR_vulkan_enable & XR_KHR_vulkan_enable2 扩展去重注入与绑定校验
// =============================================================================

static MOCK_VK_INSTANCE_EXTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static MOCK_VK_DEVICE_EXTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static MOCK_VK_PNEXT_PRESERVED: Mutex<usize> = Mutex::new(0);

const MOCK_VK_INSTANCE_HANDLE: VkInstance = 0x1111_0000usize as VkInstance;
const MOCK_VK_PHYS_HANDLE: VkPhysicalDevice = 0x2222_0000usize as VkPhysicalDevice;
const MOCK_VK_DEVICE_HANDLE: VkDevice = 0x3333_0000usize as VkDevice;

unsafe extern "system" fn mock_vk_create_instance(
    ci: *const VkInstanceCreateInfoRaw,
    _alloc: *const VkAllocationCallbacks,
    out_inst: *mut VkInstance,
) -> VkResult {
    let info = unsafe { &*ci };
    *MOCK_VK_PNEXT_PRESERVED.lock().unwrap() = info.p_next as usize;
    let mut collected = Vec::new();
    for i in 0..(info.enabled_extension_count as usize) {
        let s = unsafe { CStr::from_ptr(*info.pp_enabled_extension_names.add(i)) }
            .to_string_lossy()
            .into_owned();
        collected.push(s);
    }
    *MOCK_VK_INSTANCE_EXTS.lock().unwrap() = collected;
    unsafe {
        *out_inst = MOCK_VK_INSTANCE_HANDLE;
    }
    VK_SUCCESS
}

unsafe extern "system" fn mock_vk_enumerate_physical_devices(
    _inst: VkInstance,
    count: *mut u32,
    devices: *mut VkPhysicalDevice,
) -> VkResult {
    unsafe {
        if devices.is_null() {
            *count = 1;
        } else {
            *count = 1;
            *devices = MOCK_VK_PHYS_HANDLE;
        }
    }
    VK_SUCCESS
}

unsafe extern "system" fn mock_vk_create_device(
    _phys: VkPhysicalDevice,
    ci: *const VkDeviceCreateInfoRaw,
    _alloc: *const VkAllocationCallbacks,
    out_dev: *mut VkDevice,
) -> VkResult {
    let info = unsafe { &*ci };
    let mut collected = Vec::new();
    for i in 0..(info.enabled_extension_count as usize) {
        let s = unsafe { CStr::from_ptr(*info.pp_enabled_extension_names.add(i)) }
            .to_string_lossy()
            .into_owned();
        collected.push(s);
    }
    *MOCK_VK_DEVICE_EXTS.lock().unwrap() = collected;
    unsafe {
        *out_dev = MOCK_VK_DEVICE_HANDLE;
    }
    VK_SUCCESS
}

unsafe extern "system" fn mock_vk_get_instance_proc_addr(
    _inst: VkInstance,
    name: *const c_char,
) -> Option<unsafe extern "system" fn()> {
    let n = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
    match n {
        "vkCreateInstance" => Some(unsafe {
            transmute::<
                unsafe extern "system" fn(
                    *const VkInstanceCreateInfoRaw,
                    *const VkAllocationCallbacks,
                    *mut VkInstance,
                ) -> VkResult,
                unsafe extern "system" fn(),
            >(mock_vk_create_instance)
        }),
        "vkEnumeratePhysicalDevices" => Some(unsafe {
            transmute::<
                unsafe extern "system" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> VkResult,
                unsafe extern "system" fn(),
            >(mock_vk_enumerate_physical_devices)
        }),
        "vkCreateDevice" => Some(unsafe {
            transmute::<
                unsafe extern "system" fn(
                    VkPhysicalDevice,
                    *const VkDeviceCreateInfoRaw,
                    *const VkAllocationCallbacks,
                    *mut VkDevice,
                ) -> VkResult,
                unsafe extern "system" fn(),
            >(mock_vk_create_device)
        }),
        _ => None,
    }
}

unsafe extern "system" fn mock_vk_enum_dev_exts_no_drm_modifier(
    _phys: VkPhysicalDevice,
    _layer: *const c_char,
    count: *mut u32,
    props: *mut VkExtensionPropertiesRaw,
) -> VkResult {
    const SUPPORTED: &[&[u8]] = &[
        b"VK_KHR_swapchain",
        b"VK_KHR_external_memory",
        b"VK_KHR_external_memory_fd",
        b"VK_EXT_external_memory_dma_buf",
        b"VK_KHR_external_semaphore",
        b"VK_KHR_external_semaphore_fd",
    ];
    unsafe {
        if props.is_null() {
            *count = SUPPORTED.len() as u32;
            return VK_SUCCESS;
        }
        let cap = (*count as usize).min(SUPPORTED.len());
        for (i, &name) in SUPPORTED.iter().take(cap).enumerate() {
            let dst = &mut *props.add(i);
            dst.extension_name = [0; 256];
            for (j, &b) in name.iter().enumerate() {
                dst.extension_name[j] = b as c_char;
            }
            dst.spec_version = 1;
        }
        *count = cap as u32;
    }
    VK_SUCCESS
}

unsafe extern "system" fn mock_vk_gipa_no_drm_modifier(
    inst: VkInstance,
    name: *const c_char,
) -> Option<unsafe extern "system" fn()> {
    let n = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
    if n == "vkEnumerateDeviceExtensionProperties" {
        return Some(unsafe {
            transmute::<
                unsafe extern "system" fn(
                    VkPhysicalDevice,
                    *const c_char,
                    *mut u32,
                    *mut VkExtensionPropertiesRaw,
                ) -> VkResult,
                unsafe extern "system" fn(),
            >(mock_vk_enum_dev_exts_no_drm_modifier)
        });
    }
    unsafe { mock_vk_get_instance_proc_addr(inst, name) }
}

#[test]
fn vulkan_enable_and_enable2_inject_deduplicated_extensions_and_validate_binding() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("vulkan-enable", 1);
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_KHR_vulkan_enable", c"XR_KHR_vulkan_enable2"])
        .expect("创建 Vulkan 扩展实例失败");

    let get_sys: pfn::GetSystem = unsafe { load_fn(gipa, inst, c"xrGetSystem") };
    let mut sys_id = SystemId::NULL;
    let sys_info = SystemGetInfo {
        ty: SystemGetInfo::TYPE,
        next: ptr::null(),
        form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
    };
    assert_eq!(
        unsafe { get_sys(inst, &raw const sys_info, &raw mut sys_id) },
        XrResult::SUCCESS
    );

    // 1) XR_KHR_vulkan_enable (v1) 扩展字符串查询
    let get_vk_inst_exts: pfn::GetVulkanInstanceExtensionsKHR =
        unsafe { load_fn(gipa, inst, c"xrGetVulkanInstanceExtensionsKHR") };
    let get_vk_dev_exts: pfn::GetVulkanDeviceExtensionsKHR =
        unsafe { load_fn(gipa, inst, c"xrGetVulkanDeviceExtensionsKHR") };

    let mut len = 0u32;
    assert_eq!(
        unsafe { get_vk_inst_exts(inst, sys_id, 0, &raw mut len, ptr::null_mut()) },
        XrResult::SUCCESS
    );
    let mut buf = vec![0 as c_char; len as usize];
    assert_eq!(
        unsafe { get_vk_inst_exts(inst, sys_id, len, &raw mut len, buf.as_mut_ptr()) },
        XrResult::SUCCESS
    );
    let inst_ext_str = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_str().unwrap();
    for req in REQUIRED_VK_INSTANCE_EXTENSIONS {
        assert!(inst_ext_str.contains(req.to_str().unwrap()));
    }

    assert_eq!(
        unsafe { get_vk_dev_exts(inst, sys_id, 0, &raw mut len, ptr::null_mut()) },
        XrResult::SUCCESS
    );
    let mut dev_buf = vec![0 as c_char; len as usize];
    assert_eq!(
        unsafe { get_vk_dev_exts(inst, sys_id, len, &raw mut len, dev_buf.as_mut_ptr()) },
        XrResult::SUCCESS
    );
    let dev_ext_str = unsafe { CStr::from_ptr(dev_buf.as_ptr()) }
        .to_str()
        .unwrap();
    for req in REQUIRED_VK_DEVICE_EXTENSIONS {
        assert!(dev_ext_str.contains(req.to_str().unwrap()));
    }

    // 2) XR_KHR_vulkan_enable2 (v2)：注入去重扩展且保留调用方 pNext
    let create_vk_inst: pfn::CreateVulkanInstanceKHR =
        unsafe { load_fn(gipa, inst, c"xrCreateVulkanInstanceKHR") };
    let get_vk_phys2: pfn::GetVulkanGraphicsDevice2KHR =
        unsafe { load_fn(gipa, inst, c"xrGetVulkanGraphicsDevice2KHR") };
    let create_vk_dev: pfn::CreateVulkanDeviceKHR =
        unsafe { load_fn(gipa, inst, c"xrCreateVulkanDeviceKHR") };
    let get_vk_reqs2: pfn::GetVulkanGraphicsRequirements2KHR =
        unsafe { load_fn(gipa, inst, c"xrGetVulkanGraphicsRequirements2KHR") };

    let caller_inst_exts = [
        c"VK_KHR_surface".as_ptr(),
        // 故意重复传入一个必需扩展以验证严格去重
        c"VK_KHR_external_memory_capabilities".as_ptr(),
    ];
    let sentinel_pnext = 0xDEAD_BEEFusize as *const c_void;
    let raw_inst_ci = VkInstanceCreateInfoRaw {
        s_type: 1,
        p_next: sentinel_pnext,
        flags: 0,
        p_application_info: ptr::null(),
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: caller_inst_exts.len() as u32,
        pp_enabled_extension_names: caller_inst_exts.as_ptr(),
    };
    let xr_vk_inst_ci = VulkanInstanceCreateInfoKHR {
        ty: VulkanInstanceCreateInfoKHR::TYPE,
        next: ptr::null(),
        system_id: sys_id,
        create_flags: VulkanInstanceCreateFlagsKHR::EMPTY,
        pfn_get_instance_proc_addr: Some(mock_vk_get_instance_proc_addr),
        vulkan_create_info: (&raw const raw_inst_ci).cast::<VkInstanceCreateInfo>(),
        vulkan_allocator: ptr::null(),
    };
    let mut vk_inst: VkInstance = ptr::null();
    let mut vk_res: VkResult = -1;
    assert_eq!(
        unsafe {
            create_vk_inst(
                inst,
                &raw const xr_vk_inst_ci,
                &raw mut vk_inst,
                &raw mut vk_res,
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(vk_res, VK_SUCCESS);
    assert_eq!(vk_inst, MOCK_VK_INSTANCE_HANDLE);
    assert_eq!(
        *MOCK_VK_PNEXT_PRESERVED.lock().unwrap(),
        sentinel_pnext as usize
    );
    let injected_inst = MOCK_VK_INSTANCE_EXTS.lock().unwrap().clone();
    assert_eq!(injected_inst[0], "VK_KHR_surface");
    assert_eq!(
        injected_inst
            .iter()
            .filter(|e| e.as_str() == "VK_KHR_external_memory_capabilities")
            .count(),
        1,
        "重复扩展必须去重"
    );
    for req in REQUIRED_VK_INSTANCE_EXTENSIONS {
        assert!(injected_inst.iter().any(|e| e == req.to_str().unwrap()));
    }

    let get_dev_info = VulkanGraphicsDeviceGetInfoKHR {
        ty: VulkanGraphicsDeviceGetInfoKHR::TYPE,
        next: ptr::null(),
        system_id: sys_id,
        vulkan_instance: vk_inst,
    };
    let mut vk_phys: VkPhysicalDevice = ptr::null();
    assert_eq!(
        unsafe { get_vk_phys2(inst, &raw const get_dev_info, &raw mut vk_phys) },
        XrResult::SUCCESS
    );
    assert_eq!(vk_phys, MOCK_VK_PHYS_HANDLE);

    let caller_dev_exts = [
        c"VK_KHR_swapchain".as_ptr(),
        c"VK_EXT_external_memory_dma_buf".as_ptr(),
    ];
    let raw_dev_ci = VkDeviceCreateInfoRaw {
        s_type: 3,
        p_next: ptr::null(),
        flags: 0,
        queue_create_info_count: 0,
        p_queue_create_infos: ptr::null(),
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: caller_dev_exts.len() as u32,
        pp_enabled_extension_names: caller_dev_exts.as_ptr(),
        p_enabled_features: ptr::null(),
    };
    let xr_vk_dev_ci = VulkanDeviceCreateInfoKHR {
        ty: VulkanDeviceCreateInfoKHR::TYPE,
        next: ptr::null(),
        system_id: sys_id,
        create_flags: VulkanDeviceCreateFlagsKHR::EMPTY,
        pfn_get_instance_proc_addr: Some(mock_vk_get_instance_proc_addr),
        vulkan_physical_device: vk_phys,
        vulkan_create_info: (&raw const raw_dev_ci).cast::<VkDeviceCreateInfo>(),
        vulkan_allocator: ptr::null(),
    };
    let mut vk_dev: VkDevice = ptr::null();
    assert_eq!(
        unsafe {
            create_vk_dev(
                inst,
                &raw const xr_vk_dev_ci,
                &raw mut vk_dev,
                &raw mut vk_res,
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(vk_res, VK_SUCCESS);
    assert_eq!(vk_dev, MOCK_VK_DEVICE_HANDLE);
    let injected_dev = MOCK_VK_DEVICE_EXTS.lock().unwrap().clone();
    assert_eq!(injected_dev[0], "VK_KHR_swapchain");
    assert_eq!(
        injected_dev
            .iter()
            .filter(|e| e.as_str() == "VK_EXT_external_memory_dma_buf")
            .count(),
        1
    );
    for req in REQUIRED_VK_DEVICE_EXTENSIONS {
        assert!(injected_dev.iter().any(|e| e == req.to_str().unwrap()));
    }

    // 2b) 当物理设备枚举出不支持 VK_EXT_image_drm_format_modifier 时，仅注入设备实际支持的可选扩展，避免 vkCreateDevice 失败
    let caller_only_swapchain = [c"VK_KHR_swapchain".as_ptr()];
    let raw_dev_ci_no_drm = VkDeviceCreateInfoRaw {
        enabled_extension_count: caller_only_swapchain.len() as u32,
        pp_enabled_extension_names: caller_only_swapchain.as_ptr(),
        ..raw_dev_ci
    };
    let xr_vk_dev_ci_no_drm = VulkanDeviceCreateInfoKHR {
        pfn_get_instance_proc_addr: Some(mock_vk_gipa_no_drm_modifier),
        vulkan_create_info: (&raw const raw_dev_ci_no_drm).cast::<VkDeviceCreateInfo>(),
        ..xr_vk_dev_ci
    };
    let mut vk_dev_no_drm: VkDevice = ptr::null();
    assert_eq!(
        unsafe {
            create_vk_dev(
                inst,
                &raw const xr_vk_dev_ci_no_drm,
                &raw mut vk_dev_no_drm,
                &raw mut vk_res,
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(vk_res, VK_SUCCESS);
    let injected_no_drm = MOCK_VK_DEVICE_EXTS.lock().unwrap().clone();
    assert!(
        injected_no_drm
            .iter()
            .any(|e| e == "VK_KHR_external_memory")
    );
    assert!(
        injected_no_drm
            .iter()
            .any(|e| e == "VK_KHR_external_memory_fd")
    );
    assert!(
        injected_no_drm
            .iter()
            .any(|e| e == "VK_EXT_external_memory_dma_buf")
    );
    assert!(
        injected_no_drm
            .iter()
            .any(|e| e == "VK_KHR_external_semaphore")
    );
    assert!(
        injected_no_drm
            .iter()
            .any(|e| e == "VK_KHR_external_semaphore_fd")
    );
    assert!(
        !injected_no_drm
            .iter()
            .any(|e| e == "VK_EXT_image_drm_format_modifier"),
        "不支持 DRM modifier 的设备不应被强行注入 VK_EXT_image_drm_format_modifier: {injected_no_drm:?}"
    );

    // 3) 未调用 xrGetVulkanGraphicsRequirements(2)KHR 前创建 Vulkan Session 必须返回 ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING
    let create_sess: pfn::CreateSession = unsafe { load_fn(gipa, inst, c"xrCreateSession") };
    let binding = GraphicsBindingVulkanKHR {
        ty: GraphicsBindingVulkanKHR::TYPE,
        next: ptr::null(),
        instance: vk_inst,
        physical_device: vk_phys,
        device: vk_dev,
        queue_family_index: 0,
        queue_index: 0,
    };
    let sess_ci = SessionCreateInfo {
        ty: SessionCreateInfo::TYPE,
        next: (&raw const binding).cast::<c_void>(),
        create_flags: SessionCreateFlags::EMPTY,
        system_id: sys_id,
    };
    let mut sess = Session::NULL;
    assert_eq!(
        unsafe { create_sess(inst, &raw const sess_ci, &raw mut sess) },
        XrResult::ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING
    );

    // 调用 GraphicsRequirements2 后校验空设备拒绝与合法绑定创建成功
    let mut reqs = GraphicsRequirementsVulkanKHR {
        ty: GraphicsRequirementsVulkanKHR::TYPE,
        next: ptr::null_mut(),
        min_api_version_supported: Version::new(0, 0, 0),
        max_api_version_supported: Version::new(0, 0, 0),
    };
    assert_eq!(
        unsafe { get_vk_reqs2(inst, sys_id, &raw mut reqs) },
        XrResult::SUCCESS
    );
    assert!(reqs.min_api_version_supported >= Version::new(1, 1, 0));

    let bad_binding = GraphicsBindingVulkanKHR {
        device: ptr::null(),
        ..binding
    };
    let bad_sess_ci = SessionCreateInfo {
        next: (&raw const bad_binding).cast::<c_void>(),
        ..sess_ci
    };
    assert_eq!(
        unsafe { create_sess(inst, &raw const bad_sess_ci, &raw mut sess) },
        XrResult::ERROR_GRAPHICS_DEVICE_INVALID
    );

    assert_eq!(
        unsafe { create_sess(inst, &raw const sess_ci, &raw mut sess) },
        XrResult::SUCCESS
    );
    assert_ne!(sess, Session::NULL);

    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}
