use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs;
use std::mem::transmute;
use std::os::unix::io::AsFd;
use std::os::unix::net::UnixListener;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use openxr_pico::ipc::ENV_OPENXR_SOCKET;
use openxr_sys::platform::{
    VkAllocationCallbacks, VkDevice, VkInstance, VkPhysicalDevice, VkResult,
};
use openxr_sys::{
    ApplicationInfo, FormFactor, GraphicsBindingVulkanKHR, GraphicsRequirementsVulkanKHR, Handle,
    Instance, InstanceCreateFlags, InstanceCreateInfo, Result as XrResult, Session,
    SessionCreateFlags, SessionCreateInfo, Swapchain, SwapchainCreateFlags, SwapchainCreateInfo,
    SwapchainUsageFlags, SystemGetInfo, SystemId, Version, VulkanInstanceCreateFlagsKHR,
    VulkanInstanceCreateInfoKHR, pfn,
};
use pico_ipc::render::{
    CreateSessionOk, CreateSwapchainOk, DestroySessionOk, DestroySwapchainOk, ImportedGpuImageDesc,
    RenderHandshakeOk, RenderOkEnvelope, RenderRequestEnvelope, SwapchainBacking,
    recv_render_request, send_render_response,
};
use pico_ipc::shm::TrackingShmWriter;
use pico_ipc::version::IpcVersion;

use crate::harness::{
    ScopedTempDir, copy_name, count_open_fds, load_fn, make_sealed_dummy_fd, negotiate_gipa,
};
use crate::vulkan_fd_import::{
    TestVkBaseIn, TestVkDedicatedAllocInfo, TestVkImportMemFd, TestVkMemAllocInfo, TestVkMemReqs,
    test_vk_bind_image_memory, test_vk_create_inst, test_vk_destroy_image, test_vk_free_memory,
};

static VK2_IMAGE_MEM_REQS_BITS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0b111);
static VK2_LAST_SELECTED_MEM_TYPE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(u32::MAX);
static VK2_LAST_TILING: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
static VK2_LAST_HANDLE_TYPE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static VK2_LAST_ARRAY_LAYERS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static VK2_LAST_SAMPLES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static VK2_LAST_HAS_DRM_INFO: AtomicBool = AtomicBool::new(false);
static VK2_LAST_HAS_DEDICATED_INFO: AtomicBool = AtomicBool::new(false);
static VK2_FD_PROPS_CALLS: AtomicUsize = AtomicUsize::new(0);
static VK2_SRV_SEND_DRM_MODIFIER: AtomicBool = AtomicBool::new(false);

#[repr(C)]
struct TestVkExtent3D {
    width: u32,
    height: u32,
    depth: u32,
}

#[repr(C)]
struct TestVkImageCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    image_type: i32,
    format: u32,
    extent: TestVkExtent3D,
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
struct TestVkExternalMemImageCi {
    s_type: i32,
    p_next: *const c_void,
    handle_types: u32,
}

#[repr(C)]
struct TestVkMemFdProps {
    s_type: i32,
    p_next: *mut c_void,
    memory_type_bits: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TestVkMemoryType {
    property_flags: u32,
    heap_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TestVkMemoryHeap {
    size: u64,
    flags: u32,
}

#[repr(C)]
struct TestVkPhysMemPropsFull {
    memory_type_count: u32,
    memory_types: [TestVkMemoryType; 32],
    memory_heap_count: u32,
    memory_heaps: [TestVkMemoryHeap; 16],
}

unsafe extern "system" fn test_vk2_get_phys_mem_props(
    _phys: VkPhysicalDevice,
    props: *mut TestVkPhysMemPropsFull,
) {
    unsafe {
        (*props).memory_type_count = 3;
        // type 0: 非 DEVICE_LOCAL
        (*props).memory_types[0] = TestVkMemoryType {
            property_flags: 0x2,
            heap_index: 0,
        };
        // type 1: DEVICE_LOCAL（首选显存类型）
        (*props).memory_types[1] = TestVkMemoryType {
            property_flags: 0x1,
            heap_index: 0,
        };
        // type 2: 非 DEVICE_LOCAL
        (*props).memory_types[2] = TestVkMemoryType {
            property_flags: 0x2,
            heap_index: 0,
        };
    }
}

unsafe extern "system" fn test_vk2_create_image(
    _dev: VkDevice,
    ci_raw: *const TestVkImageCreateInfo,
    _alloc: *const VkAllocationCallbacks,
    out: *mut u64,
) -> VkResult {
    let ci = unsafe { &*ci_raw };
    VK2_LAST_TILING.store(ci.tiling, Ordering::Relaxed);
    VK2_LAST_ARRAY_LAYERS.store(ci.array_layers, Ordering::Relaxed);
    VK2_LAST_SAMPLES.store(ci.samples, Ordering::Relaxed);
    VK2_LAST_HAS_DRM_INFO.store(false, Ordering::Relaxed);
    VK2_LAST_HANDLE_TYPE.store(0, Ordering::Relaxed);

    let mut next = ci.p_next;
    while !next.is_null() {
        let base = unsafe { &*next.cast::<TestVkBaseIn>() };
        if base.s_type == 1_000_072_001 {
            let ext = unsafe { &*next.cast::<TestVkExternalMemImageCi>() };
            VK2_LAST_HANDLE_TYPE.store(ext.handle_types, Ordering::Relaxed);
        } else if base.s_type == 1_000_158_004 {
            VK2_LAST_HAS_DRM_INFO.store(true, Ordering::Relaxed);
        }
        next = base.p_next;
    }

    unsafe { *out = 0x7100_0001 };
    0
}

unsafe extern "system" fn test_vk2_get_image_mem_reqs(
    _dev: VkDevice,
    _img: u64,
    reqs: *mut TestVkMemReqs,
) {
    unsafe {
        (*reqs).size = 4096;
        (*reqs).alignment = 256;
        (*reqs).memory_type_bits = VK2_IMAGE_MEM_REQS_BITS.load(Ordering::Relaxed);
    }
}

unsafe extern "system" fn test_vk2_get_mem_fd_props(
    _dev: VkDevice,
    _handle_type: u32,
    _fd: c_int,
    _props: *mut TestVkMemFdProps,
) -> VkResult {
    // 严格遵守 Vulkan 规范 VUID-vkGetMemoryFdPropertiesKHR-handleType-00674：
    // 统一走 OPAQUE_FD 后不得再调用 vkGetMemoryFdPropertiesKHR
    VK2_FD_PROPS_CALLS.fetch_add(1, Ordering::Relaxed);
    panic!("OPAQUE_FD 路径严禁调用 vkGetMemoryFdPropertiesKHR");
}

unsafe extern "system" fn test_vk2_allocate_memory(
    _dev: VkDevice,
    ai: *const TestVkMemAllocInfo,
    _alloc: *const VkAllocationCallbacks,
    out_mem: *mut u64,
) -> VkResult {
    let info = unsafe { &*ai };
    VK2_LAST_SELECTED_MEM_TYPE.store(info.memory_type_index, Ordering::Relaxed);
    let import = unsafe { &*info.p_next.cast::<TestVkImportMemFd>() };
    assert_eq!(import.handle_type, 0x0000_0001);
    let has_dedicated = if !import.p_next.is_null() {
        let ded = unsafe { &*import.p_next.cast::<TestVkDedicatedAllocInfo>() };
        ded.s_type == 1_000_127_001 && ded.image == 0x7100_0001 && ded.buffer == 0
    } else {
        false
    };
    VK2_LAST_HAS_DEDICATED_INFO.store(has_dedicated, Ordering::Relaxed);
    let rc = unsafe { libc::close(import.fd) };
    assert_eq!(rc, 0);
    unsafe { *out_mem = 0x8100_0001 };
    0
}

unsafe extern "system" fn test_vk2_gdpa(
    _dev: VkDevice,
    name: *const c_char,
) -> Option<unsafe extern "system" fn()> {
    let n = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
    unsafe {
        match n {
            "vkCreateImage" => Some(transmute::<
                unsafe extern "system" fn(
                    VkDevice,
                    *const TestVkImageCreateInfo,
                    *const VkAllocationCallbacks,
                    *mut u64,
                ) -> VkResult,
                unsafe extern "system" fn(),
            >(test_vk2_create_image)),
            "vkDestroyImage" => Some(transmute::<
                unsafe extern "system" fn(VkDevice, u64, *const VkAllocationCallbacks),
                unsafe extern "system" fn(),
            >(test_vk_destroy_image)),
            "vkGetImageMemoryRequirements" => Some(transmute::<
                unsafe extern "system" fn(VkDevice, u64, *mut TestVkMemReqs),
                unsafe extern "system" fn(),
            >(test_vk2_get_image_mem_reqs)),
            "vkGetMemoryFdPropertiesKHR" => Some(transmute::<
                unsafe extern "system" fn(VkDevice, u32, c_int, *mut TestVkMemFdProps) -> VkResult,
                unsafe extern "system" fn(),
            >(test_vk2_get_mem_fd_props)),
            "vkAllocateMemory" => Some(transmute::<
                unsafe extern "system" fn(
                    VkDevice,
                    *const TestVkMemAllocInfo,
                    *const VkAllocationCallbacks,
                    *mut u64,
                ) -> VkResult,
                unsafe extern "system" fn(),
            >(test_vk2_allocate_memory)),
            "vkFreeMemory" => Some(transmute::<
                unsafe extern "system" fn(VkDevice, u64, *const VkAllocationCallbacks),
                unsafe extern "system" fn(),
            >(test_vk_free_memory)),
            "vkBindImageMemory" => Some(transmute::<
                unsafe extern "system" fn(VkDevice, u64, u64, u64) -> VkResult,
                unsafe extern "system" fn(),
            >(test_vk_bind_image_memory)),
            _ => None,
        }
    }
}

unsafe extern "system" fn test_vk2_gipa(
    _inst: VkInstance,
    name: *const c_char,
) -> Option<unsafe extern "system" fn()> {
    let n = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
    unsafe {
        match n {
            "vkCreateInstance" => Some(transmute::<
                unsafe extern "system" fn(
                    *const openxr_pico::vulkan::VkInstanceCreateInfoRaw,
                    *const VkAllocationCallbacks,
                    *mut VkInstance,
                ) -> VkResult,
                unsafe extern "system" fn(),
            >(test_vk_create_inst)),
            "vkGetPhysicalDeviceMemoryProperties" => {
                Some(transmute::<
                    unsafe extern "system" fn(VkPhysicalDevice, *mut TestVkPhysMemPropsFull),
                    unsafe extern "system" fn(),
                >(test_vk2_get_phys_mem_props))
            }
            "vkGetDeviceProcAddr" => Some(transmute::<
                unsafe extern "system" fn(
                    VkDevice,
                    *const c_char,
                ) -> Option<unsafe extern "system" fn()>,
                unsafe extern "system" fn(),
            >(test_vk2_gdpa)),
            _ => None,
        }
    }
}

pub(crate) fn verify_vulkan_fd_properties_array_pitch_and_msaa_constraints(baseline_fds: usize) {
    let tmp_dir = ScopedTempDir(
        std::env::temp_dir().join(format!("pico-oxr-vk-props-{}", std::process::id())),
    );
    let _ = fs::remove_dir_all(&tmp_dir.0);
    fs::create_dir_all(&tmp_dir.0).unwrap();
    let sock_path = tmp_dir.0.join("openxr.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let shm_writer = Arc::new(TrackingShmWriter::create("vk-props-shm").unwrap());
    let shm_bg = Arc::clone(&shm_writer);

    let srv = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut next_id = 800u64;
        loop {
            let Ok((req, _)) = recv_render_request(&stream) else {
                break;
            };
            match req {
                RenderRequestEnvelope::Handshake(_) => {
                    let ro = shm_bg.export_readonly_fd().unwrap();
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                            negotiated_version: IpcVersion::CURRENT,
                            runtime_name: "vk-props-srv".to_owned(),
                            client_token: None,
                            recommended_eye_width: 0,
                            recommended_eye_height: 0,
                        })),
                        &[ro.as_fd()],
                    )
                    .unwrap();
                }
                RenderRequestEnvelope::CreateSession(_) => {
                    next_id += 1;
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::CreateSession(CreateSessionOk {
                            session_id: next_id,
                        })),
                        &[],
                    )
                    .unwrap();
                }
                RenderRequestEnvelope::DestroySession(_) => {
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::DestroySession(DestroySessionOk)),
                        &[],
                    )
                    .unwrap();
                }
                RenderRequestEnvelope::CreateSwapchain(r) => {
                    next_id += 1;
                    let row_pitch = r.width * 4;
                    let mem_size =
                        u64::from(row_pitch) * u64::from(r.height) * u64::from(r.array_size.max(1));
                    let drm_format_modifier = VK2_SRV_SEND_DRM_MODIFIER
                        .load(Ordering::Relaxed)
                        .then_some(0);
                    let images = vec![ImportedGpuImageDesc {
                        width: r.width,
                        height: r.height,
                        format: r.format,
                        memory_size: mem_size,
                        row_pitch,
                        drm_format_modifier,
                    }];
                    let fd = make_sealed_dummy_fd("vk-props-img");
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::CreateSwapchain(CreateSwapchainOk {
                            swapchain_id: next_id,
                            backing: SwapchainBacking::ImportedGpuImages {
                                images,
                                has_sync_semaphore: false,
                            },
                        })),
                        &[fd.as_fd()],
                    )
                    .unwrap();
                    drop(fd);
                }
                RenderRequestEnvelope::DestroySwapchain(_) => {
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::DestroySwapchain(DestroySwapchainOk)),
                        &[],
                    )
                    .unwrap();
                }
                _ => break,
            }
        }
    });

    unsafe { std::env::set_var(ENV_OPENXR_SOCKET, &sock_path) };
    let gipa = negotiate_gipa();
    let create_inst: pfn::CreateInstance =
        unsafe { load_fn(gipa, Instance::NULL, c"xrCreateInstance") };
    let ext_name = c"XR_KHR_vulkan_enable2".as_ptr();
    let inst_ci = InstanceCreateInfo {
        ty: InstanceCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: InstanceCreateFlags::EMPTY,
        application_info: ApplicationInfo {
            application_name: copy_name("vk-props-test"),
            application_version: 1,
            engine_name: copy_name("test"),
            engine_version: 1,
            api_version: Version::new(1, 0, 0),
        },
        enabled_api_layer_count: 0,
        enabled_api_layer_names: ptr::null(),
        enabled_extension_count: 1,
        enabled_extension_names: &raw const ext_name,
    };
    let mut inst = Instance::NULL;
    assert_eq!(
        unsafe { create_inst(&raw const inst_ci, &raw mut inst) },
        XrResult::SUCCESS
    );
    unsafe { std::env::remove_var(ENV_OPENXR_SOCKET) };

    let get_sys: pfn::GetSystem = unsafe { load_fn(gipa, inst, c"xrGetSystem") };
    let create_vk_inst: pfn::CreateVulkanInstanceKHR =
        unsafe { load_fn(gipa, inst, c"xrCreateVulkanInstanceKHR") };
    let get_vk_reqs2: pfn::GetVulkanGraphicsRequirements2KHR =
        unsafe { load_fn(gipa, inst, c"xrGetVulkanGraphicsRequirements2KHR") };
    let create_sess: pfn::CreateSession = unsafe { load_fn(gipa, inst, c"xrCreateSession") };
    let create_sc: pfn::CreateSwapchain = unsafe { load_fn(gipa, inst, c"xrCreateSwapchain") };
    let destroy_sc: pfn::DestroySwapchain = unsafe { load_fn(gipa, inst, c"xrDestroySwapchain") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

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
    let raw_inst_ci = openxr_pico::vulkan::VkInstanceCreateInfoRaw {
        s_type: 1,
        p_next: ptr::null(),
        flags: 0,
        p_application_info: ptr::null(),
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: 0,
        pp_enabled_extension_names: ptr::null(),
    };
    let vk_inst_ci = VulkanInstanceCreateInfoKHR {
        ty: VulkanInstanceCreateInfoKHR::TYPE,
        next: ptr::null(),
        system_id: sys_id,
        create_flags: VulkanInstanceCreateFlagsKHR::EMPTY,
        pfn_get_instance_proc_addr: Some(test_vk2_gipa),
        vulkan_create_info: (&raw const raw_inst_ci)
            .cast::<openxr_sys::platform::VkInstanceCreateInfo>(),
        vulkan_allocator: ptr::null(),
    };
    let mut vk_inst: VkInstance = ptr::null();
    let mut vk_res: VkResult = -1;
    assert_eq!(
        unsafe {
            create_vk_inst(
                inst,
                &raw const vk_inst_ci,
                &raw mut vk_inst,
                &raw mut vk_res,
            )
        },
        XrResult::SUCCESS
    );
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
    let binding = GraphicsBindingVulkanKHR {
        ty: GraphicsBindingVulkanKHR::TYPE,
        next: ptr::null(),
        instance: vk_inst,
        physical_device: 0x6666_1000usize as VkPhysicalDevice,
        device: 0x7777_1000usize as VkDevice,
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
        XrResult::SUCCESS
    );

    // 1) array_size = 2，type 1 为唯一 DEVICE_LOCAL：
    //    统一走 VK_IMAGE_TILING_OPTIMAL (0) + OPAQUE_FD (0x1)，不附加 DRM modifier pNext，
    //    附带 VkMemoryDedicatedAllocateInfo，且绝不调用 vkGetMemoryFdPropertiesKHR
    VK2_SRV_SEND_DRM_MODIFIER.store(false, Ordering::Relaxed);
    VK2_IMAGE_MEM_REQS_BITS.store(0b111, Ordering::Relaxed);
    VK2_FD_PROPS_CALLS.store(0, Ordering::Relaxed);
    let sc_stereo_ci = SwapchainCreateInfo {
        ty: SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: SwapchainCreateFlags::EMPTY,
        usage_flags: SwapchainUsageFlags::COLOR_ATTACHMENT,
        format: 43,
        sample_count: 1,
        width: 256,
        height: 128,
        face_count: 1,
        array_size: 2,
        mip_count: 1,
    };
    let mut sc1 = Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sc_stereo_ci, &raw mut sc1) },
        XrResult::SUCCESS
    );
    assert_eq!(VK2_FD_PROPS_CALLS.load(Ordering::Relaxed), 0);
    assert_eq!(VK2_LAST_SELECTED_MEM_TYPE.load(Ordering::Relaxed), 1);
    assert_eq!(VK2_LAST_ARRAY_LAYERS.load(Ordering::Relaxed), 2);
    assert_eq!(VK2_LAST_TILING.load(Ordering::Relaxed), 0);
    assert_eq!(VK2_LAST_HANDLE_TYPE.load(Ordering::Relaxed), 0x0000_0001);
    assert!(!VK2_LAST_HAS_DRM_INFO.load(Ordering::Relaxed));
    assert!(VK2_LAST_HAS_DEDICATED_INFO.load(Ordering::Relaxed));
    assert_eq!(unsafe { destroy_sc(sc1) }, XrResult::SUCCESS);

    // 2) reqs.memory_type_bits 无兼容内存类型 (0)：
    //    必须报错返回 ERROR_RUNTIME_FAILURE 且零 FD 泄漏
    let fds_before_no_mem_type = count_open_fds();
    VK2_IMAGE_MEM_REQS_BITS.store(0, Ordering::Relaxed);
    let mut sc_fail = Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sc_stereo_ci, &raw mut sc_fail) },
        XrResult::ERROR_RUNTIME_FAILURE
    );
    assert_eq!(
        count_open_fds(),
        fds_before_no_mem_type,
        "无可用 memoryTypeBits 失败路径绝不能泄漏 FD"
    );

    // 3) 若服务端意外下发带 drm_format_modifier: Some(...) 的 DMA-BUF 描述：
    //    客户端未启用 DMA-BUF / DRM modifier 扩展，必须直接拒绝且零 FD 泄漏
    VK2_IMAGE_MEM_REQS_BITS.store(0b111, Ordering::Relaxed);
    VK2_SRV_SEND_DRM_MODIFIER.store(true, Ordering::Relaxed);
    let fds_before_unexpected_drm = count_open_fds();
    let mut sc_unexpected_drm = Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sc_stereo_ci, &raw mut sc_unexpected_drm) },
        XrResult::ERROR_RUNTIME_FAILURE
    );
    assert_eq!(
        count_open_fds(),
        fds_before_unexpected_drm,
        "拒绝意外的 drm_format_modifier 描述时绝不能泄漏 FD"
    );
    VK2_SRV_SEND_DRM_MODIFIER.store(false, Ordering::Relaxed);

    // 4) sample_count = 4 (> 1)：同样走 VK_IMAGE_TILING_OPTIMAL (0) + OPAQUE_FD (0x1)，
    //    附带 VkMemoryDedicatedAllocateInfo，且不调用 vkGetMemoryFdPropertiesKHR
    let sc_msaa_ci = SwapchainCreateInfo {
        sample_count: 4,
        array_size: 1,
        ..sc_stereo_ci
    };
    let mut sc_msaa = Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sc_msaa_ci, &raw mut sc_msaa) },
        XrResult::SUCCESS
    );
    assert_eq!(VK2_LAST_SAMPLES.load(Ordering::Relaxed), 4);
    assert_eq!(VK2_LAST_TILING.load(Ordering::Relaxed), 0);
    assert_eq!(VK2_LAST_HANDLE_TYPE.load(Ordering::Relaxed), 0x0000_0001);
    assert!(!VK2_LAST_HAS_DRM_INFO.load(Ordering::Relaxed));
    assert!(VK2_LAST_HAS_DEDICATED_INFO.load(Ordering::Relaxed));
    assert_eq!(
        VK2_FD_PROPS_CALLS.load(Ordering::Relaxed),
        0,
        "OPAQUE_FD 路径不应调用 vkGetMemoryFdPropertiesKHR"
    );
    assert_eq!(unsafe { destroy_sc(sc_msaa) }, XrResult::SUCCESS);

    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
    drop(shm_writer);
    srv.join().unwrap();
    drop(tmp_dir);

    assert_eq!(
        count_open_fds(),
        baseline_fds,
        "Vulkan fd_props / array_pitch / MSAA 回归测试存在 FD 泄漏"
    );
}
