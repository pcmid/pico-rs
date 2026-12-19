use std::collections::BTreeMap;
use std::fs;
use std::os::unix::io::AsFd;
use std::os::unix::net::UnixListener;
use std::ptr;
use std::sync::Arc;
use std::thread;

use openxr_pico::ipc::ENV_OPENXR_SOCKET;
use openxr_sys::{
    ApplicationInfo, CompositionLayerBaseHeader, CompositionLayerFlags, CompositionLayerProjection,
    CompositionLayerProjectionView, Duration, EnvironmentBlendMode, Extent2Di, FormFactor, Fovf,
    FrameBeginInfo, FrameEndInfo, FrameState, Handle, Instance, InstanceCreateFlags,
    InstanceCreateInfo, Offset2Di, Rect2Di, ReferenceSpaceCreateInfo, ReferenceSpaceType,
    Result as XrResult, Session, SessionBeginInfo, SessionCreateFlags, SessionCreateInfo, Space,
    Swapchain, SwapchainCreateFlags, SwapchainCreateInfo, SwapchainImageBaseHeader,
    SwapchainImageVulkanKHR, SwapchainImageWaitInfo, SwapchainSubImage, SwapchainUsageFlags,
    SystemGetInfo, SystemId, Time, Version, ViewConfigurationType, pfn,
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

use crate::harness::{
    ScopedTempDir, copy_name, count_open_fds, identity_pose, load_fn, make_sealed_dummy_fd,
    negotiate_gipa,
};

pub(crate) fn run_four_state_swapchain_lifecycle() {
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
}
