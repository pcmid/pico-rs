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
    RenderHandshakeOk, RenderOkEnvelope, RenderRequestEnvelope, RenderRpcError, SwapchainBacking,
    recv_render_request, send_render_response,
};
use pico_ipc::shm::TrackingShmWriter;
use pico_ipc::version::IpcVersion;

use crate::harness::{
    ScopedTempDir, copy_name, count_open_fds, load_fn, make_sealed_dummy_fd, negotiate_gipa,
};

static VK_IMPORTED_IMAGES: AtomicUsize = AtomicUsize::new(0);
static VK_DESTROYED_IMAGES: AtomicUsize = AtomicUsize::new(0);
static VK_FREED_MEMS: AtomicUsize = AtomicUsize::new(0);
static VK_IMPORTED_SEMS: AtomicUsize = AtomicUsize::new(0);
static VK_DESTROYED_SEMS: AtomicUsize = AtomicUsize::new(0);
static VK_FAIL_SECOND_ALLOC: AtomicBool = AtomicBool::new(false);
static VK_ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);

#[repr(C)]
pub(crate) struct TestVkBaseIn {
    pub(crate) s_type: i32,
    pub(crate) p_next: *const c_void,
}

#[repr(C)]
pub(crate) struct TestVkMemAllocInfo {
    s_type: i32,
    pub(crate) p_next: *const c_void,
    allocation_size: u64,
    pub(crate) memory_type_index: u32,
}

#[repr(C)]
pub(crate) struct TestVkImportMemFd {
    s_type: i32,
    pub(crate) p_next: *const c_void,
    pub(crate) handle_type: u32,
    pub(crate) fd: c_int,
}

#[repr(C)]
pub(crate) struct TestVkDedicatedAllocInfo {
    pub(crate) s_type: i32,
    pub(crate) p_next: *const c_void,
    pub(crate) image: u64,
    pub(crate) buffer: u64,
}

#[repr(C)]
struct TestVkImportSemFd {
    s_type: i32,
    p_next: *const c_void,
    semaphore: u64,
    flags: u32,
    handle_type: u32,
    fd: c_int,
}

#[repr(C)]
pub(crate) struct TestVkMemReqs {
    pub(crate) size: u64,
    pub(crate) alignment: u64,
    pub(crate) memory_type_bits: u32,
}

#[repr(C)]
struct TestVkPhysMemProps {
    memory_type_count: u32,
    rest: [u64; 64],
}

pub(crate) unsafe extern "system" fn test_vk_create_inst(
    _ci: *const openxr_pico::vulkan::VkInstanceCreateInfoRaw,
    _alloc: *const VkAllocationCallbacks,
    out: *mut VkInstance,
) -> VkResult {
    unsafe { *out = 0x5555_0000usize as VkInstance };
    0
}

unsafe extern "system" fn test_vk_get_phys_mem_props(
    _phys: VkPhysicalDevice,
    props: *mut TestVkPhysMemProps,
) {
    unsafe {
        (*props).memory_type_count = 2;
    }
}

unsafe extern "system" fn test_vk_create_image(
    _dev: VkDevice,
    _ci: *const c_void,
    _alloc: *const VkAllocationCallbacks,
    out: *mut u64,
) -> VkResult {
    let n = VK_IMPORTED_IMAGES.fetch_add(1, Ordering::Relaxed) + 1;
    unsafe { *out = 0x7000_0000 + n as u64 };
    0
}

pub(crate) unsafe extern "system" fn test_vk_destroy_image(
    _dev: VkDevice,
    _img: u64,
    _alloc: *const VkAllocationCallbacks,
) {
    VK_DESTROYED_IMAGES.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn test_vk_get_image_mem_reqs(
    _dev: VkDevice,
    _img: u64,
    reqs: *mut TestVkMemReqs,
) {
    unsafe {
        (*reqs).size = 4096;
        (*reqs).alignment = 256;
        (*reqs).memory_type_bits = 0x03;
    }
}

unsafe extern "system" fn test_vk_allocate_memory(
    _dev: VkDevice,
    ai: *const TestVkMemAllocInfo,
    _alloc: *const VkAllocationCallbacks,
    out_mem: *mut u64,
) -> VkResult {
    let call_idx = VK_ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
    if VK_FAIL_SECOND_ALLOC.load(Ordering::Relaxed) && call_idx == 1 {
        // 模拟第 2 张显存分配失败：按 Vulkan 规范驱动不接管 FD，由客户端关闭
        return -2; // VK_ERROR_OUT_OF_DEVICE_MEMORY
    }
    let info = unsafe { &*ai };
    assert!(!info.p_next.is_null());
    let base = unsafe { &*info.p_next.cast::<TestVkBaseIn>() };
    assert_eq!(base.s_type, 1_000_074_000); // VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR
    let import = unsafe { &*info.p_next.cast::<TestVkImportMemFd>() };
    assert_eq!(
        import.handle_type, 0x0000_0001,
        "OpenXR Swapchain 导入必须走 OPAQUE_FD_BIT_KHR"
    );
    assert!(!import.p_next.is_null());
    let dedicated = unsafe { &*import.p_next.cast::<TestVkDedicatedAllocInfo>() };
    assert_eq!(dedicated.s_type, 1_000_127_001);
    assert_ne!(dedicated.image, 0);
    assert_eq!(dedicated.buffer, 0);
    // 按 Vulkan 规范：返回 VK_SUCCESS 时驱动接管 FD 所有权并负责后续关闭
    let rc = unsafe { libc::close(import.fd) };
    assert_eq!(rc, 0, "模拟 Vulkan 驱动接管并关闭导入 FD 失败");
    unsafe { *out_mem = 0x8000_0000 + call_idx as u64 + 1 };
    0
}

pub(crate) unsafe extern "system" fn test_vk_free_memory(
    _dev: VkDevice,
    _mem: u64,
    _alloc: *const VkAllocationCallbacks,
) {
    VK_FREED_MEMS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) unsafe extern "system" fn test_vk_bind_image_memory(
    _dev: VkDevice,
    _img: u64,
    _mem: u64,
    _offset: u64,
) -> VkResult {
    0
}

unsafe extern "system" fn test_vk_create_semaphore(
    _dev: VkDevice,
    _ci: *const c_void,
    _alloc: *const VkAllocationCallbacks,
    out: *mut u64,
) -> VkResult {
    unsafe { *out = 0x9000_0001 };
    0
}

unsafe extern "system" fn test_vk_destroy_semaphore(
    _dev: VkDevice,
    _sem: u64,
    _alloc: *const VkAllocationCallbacks,
) {
    VK_DESTROYED_SEMS.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn test_vk_import_semaphore_fd(
    _dev: VkDevice,
    info: *const TestVkImportSemFd,
) -> VkResult {
    let imp = unsafe { &*info };
    assert_eq!(imp.s_type, 1_000_079_000);
    let rc = unsafe { libc::close(imp.fd) };
    assert_eq!(rc, 0, "模拟 Vulkan 驱动接管信号量 FD 失败");
    VK_IMPORTED_SEMS.fetch_add(1, Ordering::Relaxed);
    0
}

unsafe extern "system" fn test_vk_gdpa(
    _dev: VkDevice,
    name: *const c_char,
) -> Option<unsafe extern "system" fn()> {
    let n = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
    unsafe {
        match n {
            "vkCreateImage" => Some(transmute::<
                unsafe extern "system" fn(
                    VkDevice,
                    *const c_void,
                    *const VkAllocationCallbacks,
                    *mut u64,
                ) -> VkResult,
                unsafe extern "system" fn(),
            >(test_vk_create_image)),
            "vkDestroyImage" => Some(transmute::<
                unsafe extern "system" fn(VkDevice, u64, *const VkAllocationCallbacks),
                unsafe extern "system" fn(),
            >(test_vk_destroy_image)),
            "vkGetImageMemoryRequirements" => Some(transmute::<
                unsafe extern "system" fn(VkDevice, u64, *mut TestVkMemReqs),
                unsafe extern "system" fn(),
            >(test_vk_get_image_mem_reqs)),
            "vkAllocateMemory" => Some(transmute::<
                unsafe extern "system" fn(
                    VkDevice,
                    *const TestVkMemAllocInfo,
                    *const VkAllocationCallbacks,
                    *mut u64,
                ) -> VkResult,
                unsafe extern "system" fn(),
            >(test_vk_allocate_memory)),
            "vkFreeMemory" => Some(transmute::<
                unsafe extern "system" fn(VkDevice, u64, *const VkAllocationCallbacks),
                unsafe extern "system" fn(),
            >(test_vk_free_memory)),
            "vkBindImageMemory" => Some(transmute::<
                unsafe extern "system" fn(VkDevice, u64, u64, u64) -> VkResult,
                unsafe extern "system" fn(),
            >(test_vk_bind_image_memory)),
            "vkCreateSemaphore" => Some(transmute::<
                unsafe extern "system" fn(
                    VkDevice,
                    *const c_void,
                    *const VkAllocationCallbacks,
                    *mut u64,
                ) -> VkResult,
                unsafe extern "system" fn(),
            >(test_vk_create_semaphore)),
            "vkDestroySemaphore" => Some(transmute::<
                unsafe extern "system" fn(VkDevice, u64, *const VkAllocationCallbacks),
                unsafe extern "system" fn(),
            >(test_vk_destroy_semaphore)),
            "vkImportSemaphoreFdKHR" => Some(transmute::<
                unsafe extern "system" fn(VkDevice, *const TestVkImportSemFd) -> VkResult,
                unsafe extern "system" fn(),
            >(test_vk_import_semaphore_fd)),
            _ => None,
        }
    }
}

unsafe extern "system" fn test_vk_gipa(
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
            "vkGetPhysicalDeviceMemoryProperties" => Some(transmute::<
                unsafe extern "system" fn(VkPhysicalDevice, *mut TestVkPhysMemProps),
                unsafe extern "system" fn(),
            >(test_vk_get_phys_mem_props)),
            "vkGetDeviceProcAddr" => Some(transmute::<
                unsafe extern "system" fn(
                    VkDevice,
                    *const c_char,
                ) -> Option<unsafe extern "system" fn()>,
                unsafe extern "system" fn(),
            >(test_vk_gdpa)),
            _ => None,
        }
    }
}

pub(crate) fn verify_vulkan_fd_import_and_rollback_zero_leak(baseline_fds: usize) {
    let tmp_dir =
        ScopedTempDir(std::env::temp_dir().join(format!("pico-oxr-vk-fd-{}", std::process::id())));
    let _ = fs::remove_dir_all(&tmp_dir.0);
    fs::create_dir_all(&tmp_dir.0).unwrap();
    let sock_path = tmp_dir.0.join("openxr.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let shm_writer = Arc::new(TrackingShmWriter::create("vk-fd-shm").unwrap());
    let shm_bg = Arc::clone(&shm_writer);

    let srv = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut next_id = 500u64;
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
                            runtime_name: "vk-fd-srv".to_owned(),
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
                    let images = vec![
                        ImportedGpuImageDesc {
                            width: r.width,
                            height: r.height,
                            format: r.format,
                            memory_size: 4096,
                            row_pitch: r.width * 4,
                            drm_format_modifier: None,
                        };
                        2
                    ];
                    let fds = [
                        make_sealed_dummy_fd("vk-img-0"),
                        make_sealed_dummy_fd("vk-img-1"),
                        make_sealed_dummy_fd("vk-sem"),
                    ];
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::CreateSwapchain(CreateSwapchainOk {
                            swapchain_id: next_id,
                            backing: SwapchainBacking::ImportedGpuImages {
                                images,
                                has_sync_semaphore: true,
                            },
                        })),
                        &[fds[0].as_fd(), fds[1].as_fd(), fds[2].as_fd()],
                    )
                    .unwrap();
                    drop(fds);
                }
                RenderRequestEnvelope::DestroySwapchain(_) => {
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::DestroySwapchain(DestroySwapchainOk)),
                        &[],
                    )
                    .unwrap();
                }
                _ => {
                    send_render_response(
                        &stream,
                        &Err(RenderRpcError::ProtocolViolation {
                            detail: "unexpected".to_owned(),
                        }),
                        &[],
                    )
                    .unwrap();
                }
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
            application_name: copy_name("vk-fd-test"),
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
        pfn_get_instance_proc_addr: Some(test_vk_gipa),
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
        physical_device: 0x6666_0000usize as VkPhysicalDevice,
        device: 0x7777_0000usize as VkDevice,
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

    let sc_ci = SwapchainCreateInfo {
        ty: SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: SwapchainCreateFlags::EMPTY,
        usage_flags: SwapchainUsageFlags::COLOR_ATTACHMENT,
        format: 43,
        sample_count: 1,
        width: 512,
        height: 512,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };

    // 1) 成功导入路径：2 张图像 + 1 信号量全部交由 Vulkan 驱动接管，DestroySwapchain 释放全部对象
    VK_FAIL_SECOND_ALLOC.store(false, Ordering::Relaxed);
    VK_ALLOC_CALLS.store(0, Ordering::Relaxed);
    let mut sc = Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sc_ci, &raw mut sc) },
        XrResult::SUCCESS
    );
    assert_eq!(VK_IMPORTED_IMAGES.load(Ordering::Relaxed), 2);
    assert_eq!(VK_IMPORTED_SEMS.load(Ordering::Relaxed), 1);
    assert_eq!(unsafe { destroy_sc(sc) }, XrResult::SUCCESS);
    assert_eq!(VK_DESTROYED_IMAGES.load(Ordering::Relaxed), 2);
    assert_eq!(VK_FREED_MEMS.load(Ordering::Relaxed), 2);
    assert_eq!(VK_DESTROYED_SEMS.load(Ordering::Relaxed), 1);

    // 2) 第 2 张显存分配失败回滚路径：必须回滚第 1 张对象并关闭剩余全部未移交 FD，零泄漏
    VK_FAIL_SECOND_ALLOC.store(true, Ordering::Relaxed);
    VK_ALLOC_CALLS.store(0, Ordering::Relaxed);
    let mut failed_sc = Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sc_ci, &raw mut failed_sc) },
        XrResult::ERROR_RUNTIME_FAILURE
    );
    assert_eq!(VK_DESTROYED_IMAGES.load(Ordering::Relaxed), 4);
    assert_eq!(VK_FREED_MEMS.load(Ordering::Relaxed), 3);

    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
    drop(shm_writer);
    srv.join().unwrap();
    drop(tmp_dir);

    assert_eq!(
        count_open_fds(),
        baseline_fds,
        "Vulkan 外部内存 FD 导入及失败回滚测试存在 FD 泄漏"
    );
}
