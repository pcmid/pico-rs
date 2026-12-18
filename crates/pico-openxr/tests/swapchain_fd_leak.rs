//! 独立单测试二进制：四态 Swapchain `Acquire -> Wait -> Release -> EndFrame` 多帧联调、
//! 非法顺序拒绝、服务端真实 `SCM_RIGHTS` FD 导入以及 `/proc/self/fd` 零 FD 泄漏严格断言。
//!
//! 独立成单独测试二进制可避免同进程并行测试线程干扰 `/proc/self/fd` 计数基线。

use std::collections::BTreeMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs;
use std::mem::{size_of, transmute};
use std::os::unix::io::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use openxr_sys::platform::{
    VkAllocationCallbacks, VkDevice, VkInstance, VkPhysicalDevice, VkResult,
};
use openxr_sys::{
    ApplicationInfo, CURRENT_LOADER_RUNTIME_VERSION, CompositionLayerBaseHeader,
    CompositionLayerFlags, CompositionLayerProjection, CompositionLayerProjectionView, Duration,
    EnvironmentBlendMode, Extent2Di, FormFactor, Fovf, FrameBeginInfo, FrameEndInfo, FrameState,
    GraphicsBindingVulkanKHR, GraphicsRequirementsVulkanKHR, Handle, Instance, InstanceCreateFlags,
    InstanceCreateInfo, NegotiateLoaderInfo, NegotiateRuntimeRequest, Offset2Di, Posef as XrPosef,
    Quaternionf as XrQuat, Rect2Di, ReferenceSpaceCreateInfo, ReferenceSpaceType,
    Result as XrResult, Session, SessionBeginInfo, SessionCreateFlags, SessionCreateInfo, Space,
    Swapchain, SwapchainCreateFlags, SwapchainCreateInfo, SwapchainImageBaseHeader,
    SwapchainImageVulkanKHR, SwapchainImageWaitInfo, SwapchainSubImage, SwapchainUsageFlags,
    SystemGetInfo, SystemId, Time, Vector3f as XrVec3, Version, ViewConfigurationType,
    VulkanInstanceCreateFlagsKHR, VulkanInstanceCreateInfoKHR, pfn,
};
use pico_ipc::render::{
    AcquireSwapchainImageOk, BeginFrameOk, CreateSessionOk, CreateSwapchainOk, DestroySessionOk,
    DestroySwapchainOk, EndFrameOk, ImportedGpuImageDesc, ReleaseSwapchainImageOk,
    RenderHandshakeOk, RenderOkEnvelope, RenderRequestEnvelope, RenderRpcError, SwapchainBacking,
    SwapchainSlotTracker, WaitFrameOk, WaitSlotStatus, WaitSwapchainImageOk, recv_render_request,
    send_render_response,
};
use pico_ipc::shm::TrackingShmWriter;
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;

use openxr_pico::ipc::ENV_OPENXR_SOCKET;
use openxr_pico::xrNegotiateLoaderRuntimeInterface;

fn count_open_fds() -> usize {
    fs::read_dir("/proc/self/fd")
        .expect("读取 /proc/self/fd 失败")
        .count()
}

fn make_sealed_dummy_fd(label: &str) -> OwnedFd {
    let name = std::ffi::CString::new(label).unwrap();
    // SAFETY: 创建匿名测试 memfd 模拟服务端单向分配下发的外部显存/信号量 FD。
    let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    assert!(raw >= 0, "memfd_create 失败");
    unsafe { OwnedFd::from_raw_fd(raw) }
}

fn negotiate_gipa() -> pfn::GetInstanceProcAddr {
    let info = NegotiateLoaderInfo {
        struct_type: NegotiateLoaderInfo::TYPE,
        struct_version: NegotiateLoaderInfo::VERSION,
        struct_size: size_of::<NegotiateLoaderInfo>(),
        min_interface_version: 1,
        max_interface_version: CURRENT_LOADER_RUNTIME_VERSION as u32,
        min_api_version: Version::new(1, 0, 0),
        max_api_version: Version::new(1, 1, 0xFFFF),
    };
    let mut req = NegotiateRuntimeRequest {
        struct_type: NegotiateRuntimeRequest::TYPE,
        struct_version: NegotiateRuntimeRequest::VERSION,
        struct_size: size_of::<NegotiateRuntimeRequest>(),
        runtime_interface_version: 0,
        runtime_api_version: Version::new(0, 0, 0),
        get_instance_proc_addr: None,
    };
    assert_eq!(
        unsafe { xrNegotiateLoaderRuntimeInterface(&raw const info, &raw mut req) },
        XrResult::SUCCESS
    );
    req.get_instance_proc_addr.unwrap()
}

unsafe fn load_fn<T>(gipa: pfn::GetInstanceProcAddr, inst: Instance, name: &CStr) -> T {
    let mut raw: Option<pfn::VoidFunction> = None;
    let res = unsafe { gipa(inst, name.as_ptr(), &raw mut raw) };
    assert_eq!(res, XrResult::SUCCESS, "查询函数 {name:?} 失败: {res:?}");
    let ptr_val = raw.unwrap();
    unsafe { std::mem::transmute_copy(&ptr_val) }
}

fn copy_name<const N: usize>(s: &str) -> [c_char; N] {
    let mut buf = [0 as c_char; N];
    for (dst, &b) in buf.iter_mut().zip(s.as_bytes().iter()) {
        *dst = b as c_char;
    }
    buf
}

fn identity_pose() -> XrPosef {
    XrPosef {
        orientation: XrQuat {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        position: XrVec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    }
}

struct ScopedTempDir(PathBuf);

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn four_state_swapchain_multiframe_invalid_order_and_zero_fd_leak() {
    let baseline_fds = count_open_fds();

    let tmp_dir = ScopedTempDir(
        std::env::temp_dir().join(format!("pico-oxr-fd-leak-{}", std::process::id())),
    );
    let _ = fs::remove_dir_all(&tmp_dir.0);
    fs::create_dir_all(&tmp_dir.0).expect("创建临时目录失败");
    let sock_path = tmp_dir.0.join("openxr.sock");

    let listener = UnixListener::bind(&sock_path).expect("绑定 openxr.sock 失败");
    let shm_writer = Arc::new(TrackingShmWriter::create("fd-leak-shm").expect("创建 SHM 失败"));
    let shm_writer_bg = Arc::clone(&shm_writer);

    let server_thread = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept 失败");
        let mut next_id = 100u64;
        let mut swapchains: BTreeMap<u64, SwapchainSlotTracker> = BTreeMap::new();
        let mut frame_seq = 0i64;

        loop {
            let Ok((req, _fds)) = recv_render_request(&stream) else {
                break;
            };
            match req {
                RenderRequestEnvelope::Handshake(_) => {
                    let ro_fd = shm_writer_bg.export_readonly_fd().unwrap();
                    let ok = Ok(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                        negotiated_version: IpcVersion::CURRENT,
                        runtime_name: "pico-rs-fd-test".to_owned(),
                        client_token: None,
                        recommended_eye_width: 0,
                        recommended_eye_height: 0,
                    }));
                    send_render_response(&stream, &ok, &[ro_fd.as_fd()]).unwrap();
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
                RenderRequestEnvelope::EndSession(_) => {
                    for t in swapchains.values_mut() {
                        t.reset_for_end_session();
                    }
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::EndSession(pico_ipc::render::EndSessionOk)),
                        &[],
                    )
                    .unwrap();
                }
                RenderRequestEnvelope::DestroySession(_) => {
                    swapchains.clear();
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::DestroySession(DestroySessionOk)),
                        &[],
                    )
                    .unwrap();
                }
                RenderRequestEnvelope::CreateSwapchain(r) => {
                    next_id += 1;
                    // 每次 CreateSwapchain 由服务端单向分配 3 张图像 FD + 1 个同步信号量 FD（共 4 个真实 SCM_RIGHTS FD）
                    let images = vec![
                        ImportedGpuImageDesc {
                            width: r.width,
                            height: r.height,
                            format: r.format,
                            memory_size: u64::from(r.width) * u64::from(r.height) * 4,
                            row_pitch: r.width * 4,
                            drm_format_modifier: Some(0),
                        };
                        3
                    ];
                    let backing = SwapchainBacking::ImportedGpuImages {
                        images,
                        has_sync_semaphore: true,
                    };
                    let tracker = SwapchainSlotTracker::from_backing(&backing).unwrap();
                    swapchains.insert(next_id, tracker);

                    let fds = [
                        make_sealed_dummy_fd("sc-img-0"),
                        make_sealed_dummy_fd("sc-img-1"),
                        make_sealed_dummy_fd("sc-img-2"),
                        make_sealed_dummy_fd("sc-sem"),
                    ];
                    let borrowed = [
                        fds[0].as_fd(),
                        fds[1].as_fd(),
                        fds[2].as_fd(),
                        fds[3].as_fd(),
                    ];
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::CreateSwapchain(CreateSwapchainOk {
                            swapchain_id: next_id,
                            backing,
                        })),
                        &borrowed,
                    )
                    .unwrap();
                    // 服务端发送完成后立即关闭本地副本，FD 仅归客户端托管
                    drop(fds);
                }
                RenderRequestEnvelope::DestroySwapchain(r) => {
                    swapchains.remove(&r.swapchain_id);
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::DestroySwapchain(DestroySwapchainOk)),
                        &[],
                    )
                    .unwrap();
                }
                RenderRequestEnvelope::AcquireSwapchainImage(r) => {
                    let resp = match swapchains.get_mut(&r.swapchain_id) {
                        Some(t) => t.acquire().map(|slot_index| {
                            RenderOkEnvelope::AcquireSwapchainImage(AcquireSwapchainImageOk {
                                slot_index,
                            })
                        }),
                        None => Err(RenderRpcError::InvalidSwapchain {
                            swapchain_id: r.swapchain_id,
                        }),
                    };
                    send_render_response(&stream, &resp, &[]).unwrap();
                }
                RenderRequestEnvelope::WaitSwapchainImage(r) => {
                    let resp = match swapchains.get_mut(&r.swapchain_id) {
                        Some(t) => t.try_wait_acquired().map(|status| {
                            let (slot_index, timed_out) = match status {
                                WaitSlotStatus::Ready(idx) => (idx, false),
                                WaitSlotStatus::PendingConsumer(idx) => (idx, true),
                            };
                            RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                                slot_index,
                                timed_out,
                            })
                        }),
                        None => Err(RenderRpcError::InvalidSwapchain {
                            swapchain_id: r.swapchain_id,
                        }),
                    };
                    send_render_response(&stream, &resp, &[]).unwrap();
                }
                RenderRequestEnvelope::ReleaseSwapchainImage(r) => {
                    let resp = match swapchains.get_mut(&r.swapchain_id) {
                        Some(t) => t.release().map(|released_slot_index| {
                            RenderOkEnvelope::ReleaseSwapchainImage(ReleaseSwapchainImageOk {
                                released_slot_index,
                            })
                        }),
                        None => Err(RenderRpcError::InvalidSwapchain {
                            swapchain_id: r.swapchain_id,
                        }),
                    };
                    send_render_response(&stream, &resp, &[]).unwrap();
                }
                RenderRequestEnvelope::WaitFrame(_) => {
                    frame_seq += 1;
                    let predicted =
                        MonotonicNs::from_raw_ns(100_000_000_000 + frame_seq * 11_111_111);
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::WaitFrame(WaitFrameOk {
                            predicted_display_time: predicted,
                            predicted_display_period_ns: 11_111_111,
                            should_render: true,
                        })),
                        &[],
                    )
                    .unwrap();
                }
                RenderRequestEnvelope::BeginFrame(_) => {
                    send_render_response(
                        &stream,
                        &Ok(RenderOkEnvelope::BeginFrame(BeginFrameOk {
                            frame_discarded: false,
                        })),
                        &[],
                    )
                    .unwrap();
                }
                RenderRequestEnvelope::EndFrame(r) => {
                    let mut locked = Vec::new();
                    let mut err = None;
                    for layer in &r.layers {
                        for view in &layer.views {
                            let sc_id = view.sub_image.swapchain_id;
                            if locked.iter().any(|&(id, _)| id == sc_id) {
                                continue;
                            }
                            match swapchains.get_mut(&sc_id) {
                                Some(t) => match t.lock_for_end_frame() {
                                    Ok(slot) => locked.push((sc_id, slot)),
                                    Err(e) => {
                                        err = Some(e);
                                        break;
                                    }
                                },
                                None => {
                                    err = Some(RenderRpcError::InvalidSwapchain {
                                        swapchain_id: sc_id,
                                    });
                                    break;
                                }
                            }
                        }
                    }
                    // 模拟编码器消费完成归还 Free
                    for &(sc_id, slot) in &locked {
                        if let Some(t) = swapchains.get_mut(&sc_id) {
                            let _ = t.complete_consume(slot);
                        }
                    }
                    let resp = match err {
                        Some(e) => Err(e),
                        None => Ok(RenderOkEnvelope::EndFrame(EndFrameOk {
                            in_flight_slots: locked,
                        })),
                    };
                    send_render_response(&stream, &resp, &[]).unwrap();
                }
            }
        }
    });

    // SAFETY: 单测二进制独占进程，无并行测试线程竞争环境变量。
    unsafe { std::env::set_var(ENV_OPENXR_SOCKET, &sock_path) };

    let gipa = negotiate_gipa();
    let create_inst: pfn::CreateInstance =
        unsafe { load_fn(gipa, Instance::NULL, c"xrCreateInstance") };
    let ext_name = c"XR_MND_headless".as_ptr();
    let inst_ci = InstanceCreateInfo {
        ty: InstanceCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: InstanceCreateFlags::EMPTY,
        application_info: ApplicationInfo {
            application_name: copy_name("swapchain-fd-leak-test"),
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
    let create_sess: pfn::CreateSession = unsafe { load_fn(gipa, inst, c"xrCreateSession") };
    let begin_sess: pfn::BeginSession = unsafe { load_fn(gipa, inst, c"xrBeginSession") };
    let create_ref_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let create_sc: pfn::CreateSwapchain = unsafe { load_fn(gipa, inst, c"xrCreateSwapchain") };
    let destroy_sc: pfn::DestroySwapchain = unsafe { load_fn(gipa, inst, c"xrDestroySwapchain") };
    let enum_sc_imgs: pfn::EnumerateSwapchainImages =
        unsafe { load_fn(gipa, inst, c"xrEnumerateSwapchainImages") };
    let acquire_img: pfn::AcquireSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrAcquireSwapchainImage") };
    let wait_img: pfn::WaitSwapchainImage = unsafe { load_fn(gipa, inst, c"xrWaitSwapchainImage") };
    let release_img: pfn::ReleaseSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrReleaseSwapchainImage") };
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let begin_frame: pfn::BeginFrame = unsafe { load_fn(gipa, inst, c"xrBeginFrame") };
    let end_frame: pfn::EndFrame = unsafe { load_fn(gipa, inst, c"xrEndFrame") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

    let sys_info = SystemGetInfo {
        ty: SystemGetInfo::TYPE,
        next: ptr::null(),
        form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
    };
    let mut sys_id = SystemId::NULL;
    assert_eq!(
        unsafe { get_sys(inst, &raw const sys_info, &raw mut sys_id) },
        XrResult::SUCCESS
    );

    let sess_ci = SessionCreateInfo {
        ty: SessionCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: SessionCreateFlags::EMPTY,
        system_id: sys_id,
    };
    let mut sess = Session::NULL;
    assert_eq!(
        unsafe { create_sess(inst, &raw const sess_ci, &raw mut sess) },
        XrResult::SUCCESS
    );
    let begin_info = SessionBeginInfo {
        ty: SessionBeginInfo::TYPE,
        next: ptr::null(),
        primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
    };
    assert_eq!(
        unsafe { begin_sess(sess, &raw const begin_info) },
        XrResult::SUCCESS
    );

    let mut stage = Space::NULL;
    let stage_ci = ReferenceSpaceCreateInfo {
        ty: ReferenceSpaceCreateInfo::TYPE,
        next: ptr::null(),
        reference_space_type: ReferenceSpaceType::STAGE,
        pose_in_reference_space: identity_pose(),
    };
    assert_eq!(
        unsafe { create_ref_space(sess, &raw const stage_ci, &raw mut stage) },
        XrResult::SUCCESS
    );

    let sc_ci = SwapchainCreateInfo {
        ty: SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: SwapchainCreateFlags::EMPTY,
        usage_flags: SwapchainUsageFlags::COLOR_ATTACHMENT | SwapchainUsageFlags::SAMPLED,
        format: 43, // VK_FORMAT_R8G8B8A8_SRGB
        sample_count: 1,
        width: 1024,
        height: 1024,
        face_count: 1,
        array_size: 2,
        mip_count: 1,
    };

    // 记录创建 Swapchain 之前的 FD 计数，反复创建/销毁 10 次（共 40 个 SCM_RIGHTS FD）验证精确归零
    let fds_before_swapchains = count_open_fds();
    for _ in 0..10 {
        let mut sc = Swapchain::NULL;
        assert_eq!(
            unsafe { create_sc(sess, &raw const sc_ci, &raw mut sc) },
            XrResult::SUCCESS
        );
        // 创建后应精确多出 4 个受托管 FD（3 张图像 + 1 个信号量）
        assert_eq!(count_open_fds(), fds_before_swapchains + 4);

        let mut img_count = 0u32;
        assert_eq!(
            unsafe { enum_sc_imgs(sc, 0, &raw mut img_count, ptr::null_mut()) },
            XrResult::SUCCESS
        );
        assert_eq!(img_count, 3);
        let mut imgs = [SwapchainImageVulkanKHR {
            ty: SwapchainImageVulkanKHR::TYPE,
            next: ptr::null_mut(),
            image: 0,
        }; 3];
        assert_eq!(
            unsafe {
                enum_sc_imgs(
                    sc,
                    3,
                    &raw mut img_count,
                    imgs.as_mut_ptr().cast::<SwapchainImageBaseHeader>(),
                )
            },
            XrResult::SUCCESS
        );
        assert!(imgs.iter().all(|im| im.image != 0));

        assert_eq!(unsafe { destroy_sc(sc) }, XrResult::SUCCESS);
        // 销毁后 4 个 FD 必须 100% 归还关闭
        assert_eq!(
            count_open_fds(),
            fds_before_swapchains,
            "销毁 Swapchain 后检测到 FD 泄漏"
        );
    }

    // 创建正式 Swapchain 验证四态合法多帧循环与全部非法调用顺序拦截
    let mut sc = Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sc_ci, &raw mut sc) },
        XrResult::SUCCESS
    );

    let wait_info = SwapchainImageWaitInfo {
        ty: SwapchainImageWaitInfo::TYPE,
        next: ptr::null(),
        timeout: Duration::from_nanos(1_000_000_000),
    };

    // 非法顺序 1：未 Acquire 就 Wait -> ERROR_CALL_ORDER_INVALID
    assert_eq!(
        unsafe { wait_img(sc, &raw const wait_info) },
        XrResult::ERROR_CALL_ORDER_INVALID
    );
    // 非法顺序 2：未 Acquire 就 Release -> ERROR_CALL_ORDER_INVALID
    assert_eq!(
        unsafe { release_img(sc, ptr::null()) },
        XrResult::ERROR_CALL_ORDER_INVALID
    );

    // 非法顺序 3：Acquire 后未 Wait 就直接 Release -> ERROR_CALL_ORDER_INVALID
    let mut idx = u32::MAX;
    assert_eq!(
        unsafe { acquire_img(sc, ptr::null(), &raw mut idx) },
        XrResult::SUCCESS
    );
    assert_eq!(idx, 0);
    assert_eq!(
        unsafe { release_img(sc, ptr::null()) },
        XrResult::ERROR_CALL_ORDER_INVALID
    );

    // Wait 成功后重复 Wait -> ERROR_CALL_ORDER_INVALID
    assert_eq!(
        unsafe { wait_img(sc, &raw const wait_info) },
        XrResult::SUCCESS
    );
    assert_eq!(
        unsafe { wait_img(sc, &raw const wait_info) },
        XrResult::ERROR_CALL_ORDER_INVALID
    );

    // 占满其余 2 个槽位后第 4 次 Acquire 必须拒绝 -> ERROR_CALL_ORDER_INVALID
    let mut idx1 = u32::MAX;
    let mut idx2 = u32::MAX;
    assert_eq!(
        unsafe { acquire_img(sc, ptr::null(), &raw mut idx1) },
        XrResult::SUCCESS
    );
    assert_eq!(
        unsafe { acquire_img(sc, ptr::null(), &raw mut idx2) },
        XrResult::SUCCESS
    );
    let mut idx_overflow = u32::MAX;
    assert_eq!(
        unsafe { acquire_img(sc, ptr::null(), &raw mut idx_overflow) },
        XrResult::ERROR_CALL_ORDER_INVALID
    );

    // 归还 3 个已 Acquire 槽位至就绪状态
    assert_eq!(unsafe { release_img(sc, ptr::null()) }, XrResult::SUCCESS);
    assert_eq!(
        unsafe { wait_img(sc, &raw const wait_info) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { release_img(sc, ptr::null()) }, XrResult::SUCCESS);
    assert_eq!(
        unsafe { wait_img(sc, &raw const wait_info) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { release_img(sc, ptr::null()) }, XrResult::SUCCESS);

    let make_proj_views = |rect_w: i32| -> [CompositionLayerProjectionView; 2] {
        [0u32, 1u32].map(|eye| CompositionLayerProjectionView {
            ty: CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: identity_pose(),
            fov: Fovf {
                angle_left: -0.8,
                angle_right: 0.8,
                angle_up: 0.8,
                angle_down: -0.8,
            },
            sub_image: SwapchainSubImage {
                swapchain: sc,
                image_rect: Rect2Di {
                    offset: Offset2Di { x: 0, y: 0 },
                    extent: Extent2Di {
                        width: rect_w,
                        height: 1024,
                    },
                },
                image_array_index: eye,
            },
        })
    };

    // 非法顺序 4：未 WaitFrame 直接 BeginFrame -> ERROR_CALL_ORDER_INVALID
    assert_eq!(
        unsafe { begin_frame(sess, ptr::null()) },
        XrResult::ERROR_CALL_ORDER_INVALID
    );

    // 多帧合法闭环 + 越界矩形 / 未 Release 提交拒绝校验
    for frame_idx in 0..6 {
        let mut fs = FrameState {
            ty: FrameState::TYPE,
            next: ptr::null_mut(),
            predicted_display_time: Time::from_nanos(0),
            predicted_display_period: Duration::from_nanos(0),
            should_render: openxr_sys::Bool32::from_raw(0),
        };
        assert_eq!(
            unsafe { wait_frame(sess, ptr::null(), &raw mut fs) },
            XrResult::SUCCESS
        );
        let begin_fi = FrameBeginInfo {
            ty: FrameBeginInfo::TYPE,
            next: ptr::null(),
        };
        assert_eq!(
            unsafe { begin_frame(sess, &raw const begin_fi) },
            XrResult::SUCCESS
        );

        // 首帧验证越界矩形与非法空图层拒绝
        if frame_idx == 0 {
            let bad_views = make_proj_views(2048); // > width 1024
            let bad_layer = CompositionLayerProjection {
                ty: CompositionLayerProjection::TYPE,
                next: ptr::null(),
                layer_flags: CompositionLayerFlags::EMPTY,
                space: stage,
                view_count: 2,
                views: bad_views.as_ptr(),
            };
            let bad_ptr = (&raw const bad_layer).cast::<CompositionLayerBaseHeader>();
            let bad_end = FrameEndInfo {
                ty: FrameEndInfo::TYPE,
                next: ptr::null(),
                display_time: fs.predicted_display_time,
                environment_blend_mode: EnvironmentBlendMode::OPAQUE,
                layer_count: 1,
                layers: &raw const bad_ptr,
            };
            assert_eq!(
                unsafe { end_frame(sess, &raw const bad_end) },
                XrResult::ERROR_SWAPCHAIN_RECT_INVALID
            );

            let null_layer_ptr: *const CompositionLayerBaseHeader = ptr::null();
            let null_layer_end = FrameEndInfo {
                layers: &raw const null_layer_ptr,
                ..bad_end
            };
            assert_eq!(
                unsafe { end_frame(sess, &raw const null_layer_end) },
                XrResult::ERROR_LAYER_INVALID
            );
        }

        // 第 2 帧起：先验证未 Release 就 EndFrame -> 服务端拒绝并映射为 ERROR_CALL_ORDER_INVALID
        let ok_views = make_proj_views(1024);
        let ok_layer = CompositionLayerProjection {
            ty: CompositionLayerProjection::TYPE,
            next: ptr::null(),
            layer_flags: CompositionLayerFlags::EMPTY,
            space: stage,
            view_count: 2,
            views: ok_views.as_ptr(),
        };
        let ok_layer_ptr = (&raw const ok_layer).cast::<CompositionLayerBaseHeader>();
        let ok_end = FrameEndInfo {
            ty: FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: fs.predicted_display_time,
            environment_blend_mode: EnvironmentBlendMode::OPAQUE,
            layer_count: 1,
            layers: &raw const ok_layer_ptr,
        };

        if frame_idx > 0 {
            assert_eq!(
                unsafe { end_frame(sess, &raw const ok_end) },
                XrResult::ERROR_CALL_ORDER_INVALID
            );

            let mut slot = 0u32;
            assert_eq!(
                unsafe { acquire_img(sc, ptr::null(), &raw mut slot) },
                XrResult::SUCCESS
            );
            assert_eq!(
                unsafe { wait_img(sc, &raw const wait_info) },
                XrResult::SUCCESS
            );
            assert_eq!(unsafe { release_img(sc, ptr::null()) }, XrResult::SUCCESS);
        }

        assert_eq!(
            unsafe { end_frame(sess, &raw const ok_end) },
            XrResult::SUCCESS
        );
    }

    // 不显式调用 xrDestroySwapchain，直接销毁 Session 验证级联关闭全部 Swapchain FD
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(
        count_open_fds(),
        fds_before_swapchains,
        "xrDestroySession 级联清理 Swapchain 后检测到 FD 泄漏"
    );

    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);

    drop(shm_writer);
    server_thread.join().expect("模拟服务端线程异常退出");
    drop(tmp_dir);

    // 额外验证真实 Vulkan 外部内存 FD 导入路径（含成功接管关闭与中途失败回滚，均严格零 FD 泄漏）
    verify_vulkan_fd_import_and_rollback_zero_leak(baseline_fds);
    // 额外验证 vkGetMemoryFdPropertiesKHR 交集过滤、array_size=2 array_pitch 与 sample_count>1 规范约束
    verify_vulkan_fd_properties_array_pitch_and_msaa_constraints(baseline_fds);

    assert_eq!(
        count_open_fds(),
        baseline_fds,
        "全链路退出后进程打开 FD 数未回到初始基线，存在 FD 泄漏"
    );
}

static VK_IMPORTED_IMAGES: AtomicUsize = AtomicUsize::new(0);
static VK_DESTROYED_IMAGES: AtomicUsize = AtomicUsize::new(0);
static VK_FREED_MEMS: AtomicUsize = AtomicUsize::new(0);
static VK_IMPORTED_SEMS: AtomicUsize = AtomicUsize::new(0);
static VK_DESTROYED_SEMS: AtomicUsize = AtomicUsize::new(0);
static VK_FAIL_SECOND_ALLOC: AtomicBool = AtomicBool::new(false);
static VK_ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);

#[repr(C)]
struct TestVkBaseIn {
    s_type: i32,
    p_next: *const c_void,
}

#[repr(C)]
struct TestVkMemAllocInfo {
    s_type: i32,
    p_next: *const c_void,
    allocation_size: u64,
    memory_type_index: u32,
}

#[repr(C)]
struct TestVkImportMemFd {
    s_type: i32,
    p_next: *const c_void,
    handle_type: u32,
    fd: c_int,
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
struct TestVkMemReqs {
    size: u64,
    alignment: u64,
    memory_type_bits: u32,
}

#[repr(C)]
struct TestVkPhysMemProps {
    memory_type_count: u32,
    rest: [u64; 64],
}

unsafe extern "system" fn test_vk_create_inst(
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

unsafe extern "system" fn test_vk_destroy_image(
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
    // 按 Vulkan 规范：返回 VK_SUCCESS 时驱动接管 FD 所有权并负责后续关闭
    let rc = unsafe { libc::close(import.fd) };
    assert_eq!(rc, 0, "模拟 Vulkan 驱动接管并关闭导入 FD 失败");
    unsafe { *out_mem = 0x8000_0000 + call_idx as u64 + 1 };
    0
}

unsafe extern "system" fn test_vk_free_memory(
    _dev: VkDevice,
    _mem: u64,
    _alloc: *const VkAllocationCallbacks,
) {
    VK_FREED_MEMS.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn test_vk_bind_image_memory(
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

fn verify_vulkan_fd_import_and_rollback_zero_leak(baseline_fds: usize) {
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
                            drm_format_modifier: Some(0),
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

static VK2_FD_PROPS_BITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static VK2_LAST_SELECTED_MEM_TYPE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(u32::MAX);
static VK2_LAST_TILING: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
static VK2_LAST_HANDLE_TYPE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static VK2_LAST_ARRAY_LAYERS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static VK2_LAST_SAMPLES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static VK2_LAST_ARRAY_PITCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static VK2_LAST_HAS_DRM_INFO: AtomicBool = AtomicBool::new(false);
static VK2_FD_PROPS_CALLS: AtomicUsize = AtomicUsize::new(0);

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
struct TestVkSubresourceLayout {
    offset: u64,
    size: u64,
    row_pitch: u64,
    array_pitch: u64,
    depth_pitch: u64,
}

#[repr(C)]
struct TestVkDrmModifierExplicitCi {
    s_type: i32,
    p_next: *const c_void,
    drm_format_modifier: u64,
    plane_count: u32,
    p_plane_layouts: *const TestVkSubresourceLayout,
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
        // type 0: DEVICE_LOCAL（但不被 DMA-BUF FD 支持）
        (*props).memory_types[0] = TestVkMemoryType {
            property_flags: 0x1,
            heap_index: 0,
        };
        // type 1: DEVICE_LOCAL（支持 DMA-BUF FD 导入）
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
    VK2_LAST_ARRAY_PITCH.store(0, Ordering::Relaxed);
    VK2_LAST_HANDLE_TYPE.store(0, Ordering::Relaxed);

    let mut next = ci.p_next;
    while !next.is_null() {
        let base = unsafe { &*next.cast::<TestVkBaseIn>() };
        if base.s_type == 1_000_072_001 {
            let ext = unsafe { &*next.cast::<TestVkExternalMemImageCi>() };
            VK2_LAST_HANDLE_TYPE.store(ext.handle_types, Ordering::Relaxed);
        } else if base.s_type == 1_000_158_004 {
            let drm = unsafe { &*next.cast::<TestVkDrmModifierExplicitCi>() };
            VK2_LAST_HAS_DRM_INFO.store(true, Ordering::Relaxed);
            assert!(drm.plane_count >= 1 && !drm.p_plane_layouts.is_null());
            let layout = unsafe { &*drm.p_plane_layouts };
            VK2_LAST_ARRAY_PITCH.store(layout.array_pitch, Ordering::Relaxed);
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
        // type 0, 1, 2 均兼容图像本身
        (*reqs).memory_type_bits = 0b111;
    }
}

unsafe extern "system" fn test_vk2_get_mem_fd_props(
    _dev: VkDevice,
    handle_type: u32,
    _fd: c_int,
    props: *mut TestVkMemFdProps,
) -> VkResult {
    // 严格遵守 Vulkan 规范：不得对 OPAQUE_FD (0x1) 调用 vkGetMemoryFdPropertiesKHR
    assert_eq!(handle_type, 0x0000_0200);
    VK2_FD_PROPS_CALLS.fetch_add(1, Ordering::Relaxed);
    unsafe {
        assert_eq!((*props).s_type, 1_000_074_001);
        (*props).memory_type_bits = VK2_FD_PROPS_BITS.load(Ordering::Relaxed);
    }
    0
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

fn verify_vulkan_fd_properties_array_pitch_and_msaa_constraints(baseline_fds: usize) {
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
                    let images = vec![ImportedGpuImageDesc {
                        width: r.width,
                        height: r.height,
                        format: r.format,
                        memory_size: mem_size,
                        row_pitch,
                        drm_format_modifier: Some(0),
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

    // 1) array_size = 2，低位 type 0 (DEVICE_LOCAL) 不在 fd_props.memory_type_bits (0b110) 中：
    //    必须选中交集内的合法 DEVICE_LOCAL type 1，且 array_pitch == row_pitch * height
    VK2_FD_PROPS_BITS.store(0b110, Ordering::Relaxed);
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
    assert_eq!(VK2_FD_PROPS_CALLS.load(Ordering::Relaxed), 1);
    assert_eq!(VK2_LAST_SELECTED_MEM_TYPE.load(Ordering::Relaxed), 1);
    assert_eq!(VK2_LAST_ARRAY_LAYERS.load(Ordering::Relaxed), 2);
    assert_eq!(VK2_LAST_TILING.load(Ordering::Relaxed), 1_000_158_000);
    assert_eq!(VK2_LAST_HANDLE_TYPE.load(Ordering::Relaxed), 0x0000_0200);
    assert!(VK2_LAST_HAS_DRM_INFO.load(Ordering::Relaxed));
    assert_eq!(
        VK2_LAST_ARRAY_PITCH.load(Ordering::Relaxed),
        u64::from(256u32 * 4) * u64::from(128u32)
    );
    assert_eq!(unsafe { destroy_sc(sc1) }, XrResult::SUCCESS);

    // 2) fd_props.memory_type_bits 与 reqs.memory_type_bits 交集为空 (0b1000 & 0b111 == 0)：
    //    必须报错返回 ERROR_RUNTIME_FAILURE 且零 FD 泄漏
    let fds_before_empty_intersect = count_open_fds();
    VK2_FD_PROPS_BITS.store(0b1000, Ordering::Relaxed);
    let mut sc_fail = Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sc_stereo_ci, &raw mut sc_fail) },
        XrResult::ERROR_RUNTIME_FAILURE
    );
    assert_eq!(
        count_open_fds(),
        fds_before_empty_intersect,
        "memoryTypeBits 交集为空失败路径绝不能泄漏 FD"
    );

    // 3) sample_count = 4 (> 1)：自动避开禁止多重采样的 VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT，
    //    走 VK_IMAGE_TILING_OPTIMAL (0) + OPAQUE_FD (0x1)，且不附加 DRM modifier pNext
    VK2_FD_PROPS_BITS.store(0b111, Ordering::Relaxed);
    let calls_before_msaa = VK2_FD_PROPS_CALLS.load(Ordering::Relaxed);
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
    assert_eq!(
        VK2_FD_PROPS_CALLS.load(Ordering::Relaxed),
        calls_before_msaa,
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
