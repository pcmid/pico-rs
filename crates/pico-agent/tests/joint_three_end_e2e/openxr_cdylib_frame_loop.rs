use std::ptr;

use openxr_sys::{
    Bool32, CompositionLayerBaseHeader, CompositionLayerProjection, CompositionLayerProjectionView,
    EnvironmentBlendMode, Extent2Di, FrameEndInfo, FrameState, Handle, Offset2Di, Rect2Di,
    Result as XrResult, Session, Space, SpaceLocation, SpaceLocationFlags, SpaceVelocity,
    Swapchain, SwapchainCreateFlags, SwapchainCreateInfo, SwapchainImageBaseHeader,
    SwapchainImageVulkanKHR, SwapchainImageWaitInfo, SwapchainSubImage, SwapchainUsageFlags, Time,
    Vector3f as XrVector3f, View, ViewConfigurationType, ViewLocateInfo, ViewState, ViewStateFlags,
};
use pico_agent::runtime::RuntimeControlCommand;
use pico_ipc::time::MonotonicNs;
use tokio::sync::oneshot;

use crate::openxr_cdylib_e2e::{OpenXrFns, identity_xr_pose};

pub(crate) struct SwapchainFrameLoopCtx<'a> {
    pub(crate) sess: Session,
    pub(crate) local_space: Space,
    pub(crate) view_space: Space,
    pub(crate) round: u32,
    pub(crate) sample_time: MonotonicNs,
    pub(crate) rt_handle: &'a tokio::runtime::Handle,
    pub(crate) control_tx: &'a tokio::sync::mpsc::Sender<RuntimeControlCommand>,
}

pub(crate) fn run_swapchain_and_frame_loop(
    xr: &OpenXrFns,
    ctx: SwapchainFrameLoopCtx<'_>,
) -> Swapchain {
    let SwapchainFrameLoopCtx {
        sess,
        local_space,
        view_space,
        round,
        sample_time,
        rt_handle,
        control_tx,
    } = ctx;
    let &OpenXrFns {
        xr_acquire_sc,
        xr_begin_frame,
        xr_create_swapchain,
        xr_end_frame,
        xr_enum_sc_images,
        xr_locate_space,
        xr_locate_views,
        xr_release_sc,
        xr_wait_frame,
        xr_wait_sc,
        ..
    } = xr;
    // 创建 Swapchain（由 pico-agent 单向分配 3 图像 FD + 1 信号量 FD，经 SCM_RIGHTS 传入 libopenxr_pico.so）
    let mut swapchain = Swapchain::NULL;
    let sc_ci = SwapchainCreateInfo {
        ty: SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: SwapchainCreateFlags::EMPTY,
        usage_flags: SwapchainUsageFlags::COLOR_ATTACHMENT | SwapchainUsageFlags::SAMPLED,
        format: 43, // VK_FORMAT_R8G8B8A8_SRGB
        sample_count: 1,
        width: 512,
        height: 512,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };
    assert_eq!(
        unsafe { xr_create_swapchain(sess, &raw const sc_ci, &raw mut swapchain) },
        XrResult::SUCCESS
    );

    // 验证服务端确已持有 4 个 Swapchain FD（3 图像 + 1 信号量），且客户端枚举出 3 张图像句柄
    let (fd_tx, fd_rx) = oneshot::channel();
    rt_handle.block_on(async {
        control_tx
            .send(RuntimeControlCommand::QueryHeldOpenXrFds(fd_tx))
            .await
            .unwrap();
    });
    assert_eq!(rt_handle.block_on(fd_rx).unwrap(), 4);

    let mut img_count = 0u32;
    assert_eq!(
        unsafe { xr_enum_sc_images(swapchain, 0, &raw mut img_count, ptr::null_mut()) },
        XrResult::SUCCESS
    );
    assert_eq!(img_count, 3);
    let mut vk_imgs = [SwapchainImageVulkanKHR {
        ty: SwapchainImageVulkanKHR::TYPE,
        next: ptr::null_mut(),
        image: 0,
    }; 3];
    assert_eq!(
        unsafe {
            xr_enum_sc_images(
                swapchain,
                3,
                &raw mut img_count,
                vk_imgs.as_mut_ptr().cast::<SwapchainImageBaseHeader>(),
            )
        },
        XrResult::SUCCESS
    );
    assert!(vk_imgs.iter().all(|i| i.image != 0));

    // 第 0 轮验证服务端非法槽位状态机错误被 libopenxr_pico.so 零吞错映射为 ERROR_CALL_ORDER_INVALID
    if round == 0 {
        let wait_info = SwapchainImageWaitInfo {
            ty: SwapchainImageWaitInfo::TYPE,
            next: ptr::null(),
            timeout: openxr_sys::Duration::from_nanos(1_000_000),
        };
        assert_eq!(
            unsafe { xr_wait_sc(swapchain, &raw const wait_info) },
            XrResult::ERROR_CALL_ORDER_INVALID,
            "未 Acquire 直接 Wait 必须零吞错映射为 ERROR_CALL_ORDER_INVALID"
        );
        assert_eq!(
            unsafe { xr_release_sc(swapchain, ptr::null()) },
            XrResult::ERROR_CALL_ORDER_INVALID,
            "未 Acquire/Wait 直接 Release 必须零吞错映射为 ERROR_CALL_ORDER_INVALID"
        );
    }

    // 真实多帧四态循环：WaitFrame -> BeginFrame -> LocateViews & LocateSpace(同源 MonotonicNs + ±100ms 钳制) -> Acquire -> Wait -> Release -> EndFrame
    let frame_count = if round == 0 { 5 } else { 2 };
    for _ in 0..frame_count {
        let mut fs = FrameState {
            ty: FrameState::TYPE,
            next: ptr::null_mut(),
            predicted_display_time: Time::from_nanos(0),
            predicted_display_period: openxr_sys::Duration::from_nanos(0),
            should_render: Bool32::from_raw(0),
        };
        assert_eq!(
            unsafe { xr_wait_frame(sess, ptr::null(), &raw mut fs) },
            XrResult::SUCCESS
        );
        assert_eq!(fs.should_render.into_raw(), 1);
        assert!(fs.predicted_display_time.as_nanos() > 0);
        assert_eq!(
            unsafe { xr_begin_frame(sess, ptr::null()) },
            XrResult::SUCCESS
        );

        // 直接将 xrWaitFrame 返回的同源 MonotonicNs 传入 xrLocateViews 与 xrLocateSpace
        let locate_views_info = ViewLocateInfo {
            ty: ViewLocateInfo::TYPE,
            next: ptr::null(),
            view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
            display_time: fs.predicted_display_time,
            space: local_space,
        };
        let mut view_state = ViewState {
            ty: ViewState::TYPE,
            next: ptr::null_mut(),
            view_state_flags: ViewStateFlags::EMPTY,
        };
        let mut view_count = 0u32;
        let mut views = [View {
            ty: View::TYPE,
            next: ptr::null_mut(),
            pose: identity_xr_pose(),
            fov: openxr_sys::Fovf {
                angle_left: 0.0,
                angle_right: 0.0,
                angle_up: 0.0,
                angle_down: 0.0,
            },
        }; 2];
        assert_eq!(
            unsafe {
                xr_locate_views(
                    sess,
                    &raw const locate_views_info,
                    &raw mut view_state,
                    2,
                    &raw mut view_count,
                    views.as_mut_ptr(),
                )
            },
            XrResult::SUCCESS
        );
        assert_eq!(view_count, 2);
        assert!(
            view_state
                .view_state_flags
                .contains(ViewStateFlags::ORIENTATION_TRACKED | ViewStateFlags::POSITION_TRACKED)
        );

        // 校验同源 MonotonicNs 外推与 ±100ms 严格钳制（x0=1.0, vx=2.0 -> 5 秒后也只能钳制到 1.0 + 2.0*0.1 = 1.2）
        let mut vel = SpaceVelocity {
            ty: SpaceVelocity::TYPE,
            next: ptr::null_mut(),
            velocity_flags: openxr_sys::SpaceVelocityFlags::EMPTY,
            linear_velocity: XrVector3f {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
            angular_velocity: XrVector3f {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
        };
        let mut loc = SpaceLocation {
            ty: SpaceLocation::TYPE,
            next: (&raw mut vel).cast(),
            location_flags: SpaceLocationFlags::EMPTY,
            pose: identity_xr_pose(),
        };
        assert_eq!(
            unsafe {
                xr_locate_space(
                    view_space,
                    local_space,
                    fs.predicted_display_time,
                    &raw mut loc,
                )
            },
            XrResult::SUCCESS
        );
        assert!((loc.pose.position.x - 1.0).abs() < 1e-4);
        assert!((vel.linear_velocity.x - 2.0).abs() < 1e-4);

        let mut clamped_loc = SpaceLocation {
            ty: SpaceLocation::TYPE,
            next: ptr::null_mut(),
            location_flags: SpaceLocationFlags::EMPTY,
            pose: identity_xr_pose(),
        };
        let far_future = Time::from_nanos(sample_time.as_ns().saturating_add(5_000_000_000));
        assert_eq!(
            unsafe { xr_locate_space(view_space, local_space, far_future, &raw mut clamped_loc) },
            XrResult::SUCCESS
        );
        assert!(
            (clamped_loc.pose.position.x - 1.0).abs() < 1e-4,
            "M3：PC 侧严禁未来外推，+5s 查询必须保持原生位置 x=1.0，实际={}",
            clamped_loc.pose.position.x
        );

        // Swapchain Acquire -> Wait -> Release -> EndFrame
        let mut slot_idx = u32::MAX;
        assert_eq!(
            unsafe { xr_acquire_sc(swapchain, ptr::null(), &raw mut slot_idx) },
            XrResult::SUCCESS
        );
        assert!(slot_idx < 3);

        let wait_info = SwapchainImageWaitInfo {
            ty: SwapchainImageWaitInfo::TYPE,
            next: ptr::null(),
            timeout: openxr_sys::Duration::from_nanos(10_000_000),
        };
        assert_eq!(
            unsafe { xr_wait_sc(swapchain, &raw const wait_info) },
            XrResult::SUCCESS
        );
        assert_eq!(
            unsafe { xr_release_sc(swapchain, ptr::null()) },
            XrResult::SUCCESS
        );

        let proj_views = [
            CompositionLayerProjectionView {
                ty: CompositionLayerProjectionView::TYPE,
                next: ptr::null(),
                pose: views[0].pose,
                fov: views[0].fov,
                sub_image: SwapchainSubImage {
                    swapchain,
                    image_rect: Rect2Di {
                        offset: Offset2Di { x: 0, y: 0 },
                        extent: Extent2Di {
                            width: 256,
                            height: 512,
                        },
                    },
                    image_array_index: 0,
                },
            },
            CompositionLayerProjectionView {
                ty: CompositionLayerProjectionView::TYPE,
                next: ptr::null(),
                pose: views[1].pose,
                fov: views[1].fov,
                sub_image: SwapchainSubImage {
                    swapchain,
                    image_rect: Rect2Di {
                        offset: Offset2Di { x: 256, y: 0 },
                        extent: Extent2Di {
                            width: 256,
                            height: 512,
                        },
                    },
                    image_array_index: 0,
                },
            },
        ];
        let proj_layer = CompositionLayerProjection {
            ty: CompositionLayerProjection::TYPE,
            next: ptr::null(),
            layer_flags: openxr_sys::CompositionLayerFlags::EMPTY,
            space: local_space,
            view_count: 2,
            views: proj_views.as_ptr(),
        };
        let layer_ptr = (&raw const proj_layer).cast::<CompositionLayerBaseHeader>();
        let end_info = FrameEndInfo {
            ty: FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: fs.predicted_display_time,
            environment_blend_mode: EnvironmentBlendMode::OPAQUE,
            layer_count: 1,
            layers: &raw const layer_ptr,
        };
        assert_eq!(
            unsafe { xr_end_frame(sess, &raw const end_info) },
            XrResult::SUCCESS
        );
    }

    swapchain
}

pub(crate) fn verify_frame_discarded_and_pipelined_wait_frame(
    xr: &OpenXrFns,
    sess: Session,
    swapchain: Swapchain,
    local_space: Space,
) {
    let &OpenXrFns {
        xr_acquire_sc,
        xr_begin_frame,
        xr_end_frame,
        xr_release_sc,
        xr_wait_frame,
        xr_wait_sc,
        ..
    } = xr;
    let make_frame_state = || FrameState {
        ty: FrameState::TYPE,
        next: ptr::null_mut(),
        predicted_display_time: Time::from_nanos(0),
        predicted_display_period: openxr_sys::Duration::from_nanos(0),
        should_render: Bool32::from_raw(0),
    };
    let wait_info = SwapchainImageWaitInfo {
        ty: SwapchainImageWaitInfo::TYPE,
        next: ptr::null(),
        timeout: openxr_sys::Duration::from_nanos(10_000_000),
    };
    let submit_empty_end = |display_time: Time| {
        let end_info = FrameEndInfo {
            ty: FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time,
            environment_blend_mode: EnvironmentBlendMode::OPAQUE,
            layer_count: 0,
            layers: ptr::null(),
        };
        unsafe { xr_end_frame(sess, &raw const end_info) }
    };

    // 场景 A（丢帧）：WaitFrame(1) -> BeginFrame(1) [XR_SUCCESS] -> Acquire/Wait/Release
    // -> WaitFrame(2) [XR_SUCCESS] -> BeginFrame(2) [XR_FRAME_DISCARDED] -> EndFrame(2) [XR_SUCCESS]
    let mut fs1 = make_frame_state();
    assert_eq!(
        unsafe { xr_wait_frame(sess, ptr::null(), &raw mut fs1) },
        XrResult::SUCCESS
    );
    // 连续两次 WaitFrame（中间未调用 BeginFrame）必须返回 ERROR_CALL_ORDER_INVALID
    let mut fs_dup = make_frame_state();
    assert_eq!(
        unsafe { xr_wait_frame(sess, ptr::null(), &raw mut fs_dup) },
        XrResult::ERROR_CALL_ORDER_INVALID
    );
    assert_eq!(
        unsafe { xr_begin_frame(sess, ptr::null()) },
        XrResult::SUCCESS
    );
    let mut discarded_slot = u32::MAX;
    assert_eq!(
        unsafe { xr_acquire_sc(swapchain, ptr::null(), &raw mut discarded_slot) },
        XrResult::SUCCESS
    );
    assert_eq!(
        unsafe { xr_wait_sc(swapchain, &raw const wait_info) },
        XrResult::SUCCESS
    );
    assert_eq!(
        unsafe { xr_release_sc(swapchain, ptr::null()) },
        XrResult::SUCCESS
    );

    // 上一帧未 EndFrame 时合法调用下一帧 WaitFrame(2)，再 BeginFrame(2) 触发 XR_FRAME_DISCARDED
    let mut fs2 = make_frame_state();
    assert_eq!(
        unsafe { xr_wait_frame(sess, ptr::null(), &raw mut fs2) },
        XrResult::SUCCESS
    );
    assert_eq!(
        unsafe { xr_begin_frame(sess, ptr::null()) },
        XrResult::FRAME_DISCARDED,
        "未调用 EndFrame(1) 即再次 BeginFrame(2) 必须返回 XR_FRAME_DISCARDED"
    );
    assert_eq!(
        submit_empty_end(fs2.predicted_display_time),
        XrResult::SUCCESS
    );

    // 丢帧后继续跑 4 帧完整 Acquire/Wait/Release/EndFrame，验证 Swapchain 槽位零死锁
    for _ in 0..4 {
        let mut fs_next = make_frame_state();
        assert_eq!(
            unsafe { xr_wait_frame(sess, ptr::null(), &raw mut fs_next) },
            XrResult::SUCCESS
        );
        assert_eq!(
            unsafe { xr_begin_frame(sess, ptr::null()) },
            XrResult::SUCCESS
        );
        let mut slot_next = u32::MAX;
        assert_eq!(
            unsafe { xr_acquire_sc(swapchain, ptr::null(), &raw mut slot_next) },
            XrResult::SUCCESS
        );
        assert_eq!(
            unsafe { xr_wait_sc(swapchain, &raw const wait_info) },
            XrResult::SUCCESS
        );
        assert_eq!(
            unsafe { xr_release_sc(swapchain, ptr::null()) },
            XrResult::SUCCESS
        );
        let proj_views = [
            CompositionLayerProjectionView {
                ty: CompositionLayerProjectionView::TYPE,
                next: ptr::null(),
                pose: identity_xr_pose(),
                fov: openxr_sys::Fovf {
                    angle_left: -0.8,
                    angle_right: 0.8,
                    angle_up: 0.8,
                    angle_down: -0.8,
                },
                sub_image: SwapchainSubImage {
                    swapchain,
                    image_rect: Rect2Di {
                        offset: Offset2Di { x: 0, y: 0 },
                        extent: Extent2Di {
                            width: 256,
                            height: 512,
                        },
                    },
                    image_array_index: 0,
                },
            },
            CompositionLayerProjectionView {
                ty: CompositionLayerProjectionView::TYPE,
                next: ptr::null(),
                pose: identity_xr_pose(),
                fov: openxr_sys::Fovf {
                    angle_left: -0.8,
                    angle_right: 0.8,
                    angle_up: 0.8,
                    angle_down: -0.8,
                },
                sub_image: SwapchainSubImage {
                    swapchain,
                    image_rect: Rect2Di {
                        offset: Offset2Di { x: 256, y: 0 },
                        extent: Extent2Di {
                            width: 256,
                            height: 512,
                        },
                    },
                    image_array_index: 0,
                },
            },
        ];
        let proj_layer = CompositionLayerProjection {
            ty: CompositionLayerProjection::TYPE,
            next: ptr::null(),
            layer_flags: openxr_sys::CompositionLayerFlags::EMPTY,
            space: local_space,
            view_count: 2,
            views: proj_views.as_ptr(),
        };
        let layer_ptr = (&raw const proj_layer).cast::<CompositionLayerBaseHeader>();
        let end_info = FrameEndInfo {
            ty: FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: fs_next.predicted_display_time,
            environment_blend_mode: EnvironmentBlendMode::OPAQUE,
            layer_count: 1,
            layers: &raw const layer_ptr,
        };
        assert_eq!(
            unsafe { xr_end_frame(sess, &raw const end_info) },
            XrResult::SUCCESS
        );
    }

    // 场景 B（流水线顺序）：WaitFrame(1) -> BeginFrame(1) [XR_SUCCESS] -> WaitFrame(2) [XR_SUCCESS]
    // -> EndFrame(1) [XR_SUCCESS] -> BeginFrame(2) [XR_SUCCESS] -> EndFrame(2) [XR_SUCCESS]
    let mut pipe_fs1 = make_frame_state();
    assert_eq!(
        unsafe { xr_wait_frame(sess, ptr::null(), &raw mut pipe_fs1) },
        XrResult::SUCCESS
    );
    assert_eq!(
        unsafe { xr_begin_frame(sess, ptr::null()) },
        XrResult::SUCCESS
    );
    let mut pipe_fs2 = make_frame_state();
    assert_eq!(
        unsafe { xr_wait_frame(sess, ptr::null(), &raw mut pipe_fs2) },
        XrResult::SUCCESS
    );
    assert_eq!(
        submit_empty_end(pipe_fs1.predicted_display_time),
        XrResult::SUCCESS
    );
    assert_eq!(
        unsafe { xr_begin_frame(sess, ptr::null()) },
        XrResult::SUCCESS,
        "EndFrame(1) 绝不能清掉已完成的 WaitFrame(2)，BeginFrame(2) 必须返回 XR_SUCCESS"
    );
    assert_eq!(
        submit_empty_end(pipe_fs2.predicted_display_time),
        XrResult::SUCCESS
    );
}
