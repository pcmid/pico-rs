use std::os::unix::io::AsFd;
use std::os::unix::net::UnixListener;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::thread::{self};

use openxr_sys::{
    ApplicationInfo, CURRENT_API_VERSION, Duration, FormFactor, FrameState, Handle, Instance,
    InstanceCreateFlags, InstanceCreateInfo, Posef as XrPosef, Quaternionf as XrQuat,
    ReferenceSpaceCreateInfo, ReferenceSpaceType, Result as XrResult, Session, SessionBeginInfo,
    SessionCreateFlags, SessionCreateInfo, Space, SpaceLocation, SpaceLocationFlags, SystemGetInfo,
    SystemId, Time, Vector3f as XrVec3, View, ViewConfigurationType, ViewLocateInfo, ViewState,
    ViewStateFlags, pfn,
};
use pico_ipc::render::{
    BeginFrameOk, CreateSessionOk, CreateSwapchainOk, DestroySessionOk, DestroySwapchainOk,
    EndFrameOk, EndSessionOk, RenderHandshakeOk, RenderOkEnvelope, RenderRequestEnvelope,
    SwapchainBacking, WaitFrameOk, recv_render_request, send_render_response,
};
use pico_ipc::shm::{MotionPoseState, PoseFrameData, Posef, TrackingShmWriter, Vec3f};
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;

use openxr_pico::ipc::ENV_OPENXR_SOCKET;
use openxr_pico::tracking::{IDENTITY_QUAT, POSE_FLAGS_TRACKED};

use crate::harness::*;

#[test]
fn handshake_recommended_5184_resolution_and_wait_frame_locks_same_frame_pose_snapshot() {
    let gipa = negotiate_gipa();
    let dir = TestTempDir::new("rec-5184-and-pose-lock");
    let sock_path = dir.path().join("openxr.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind openxr.sock");
    let shm_writer =
        Arc::new(TrackingShmWriter::create("pico-oxr-pose-lock-5184").expect("create SHM"));
    let shm_bg = Arc::clone(&shm_writer);
    let predicted_t = MonotonicNs::from_raw_ns(80_000_000_000);
    let captured_end_frame = Arc::new(Mutex::new(None));
    let captured_end_frame_bg = Arc::clone(&captured_end_frame);

    let server_thread = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept openxr client");
        while let Ok((req, _fds)) = recv_render_request(&stream) {
            match req {
                RenderRequestEnvelope::Handshake(_) => {
                    let ro_fd = shm_bg.export_readonly_fd().unwrap();
                    let ok = Ok(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                        negotiated_version: IpcVersion::CURRENT,
                        runtime_name: "pico-rs-5184".to_owned(),
                        client_token: None,
                        recommended_eye_width: 5184,
                        recommended_eye_height: 5184,
                    }));
                    send_render_response(&stream, &ok, &[ro_fd.as_fd()]).unwrap();
                }
                RenderRequestEnvelope::CreateSession(_) => {
                    let ok = Ok(RenderOkEnvelope::CreateSession(CreateSessionOk {
                        session_id: 1,
                    }));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::CreateSwapchain(_) => {
                    let ok = Ok(RenderOkEnvelope::CreateSwapchain(CreateSwapchainOk {
                        swapchain_id: 42,
                        backing: SwapchainBacking::MetadataOnly { slot_count: 2 },
                    }));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::WaitFrame(_) => {
                    let ok = Ok(RenderOkEnvelope::WaitFrame(WaitFrameOk {
                        predicted_display_time: predicted_t,
                        predicted_display_period_ns: 11_111_111,
                        should_render: true,
                    }));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::BeginFrame(_) => {
                    let ok = Ok(RenderOkEnvelope::BeginFrame(BeginFrameOk {
                        frame_discarded: false,
                    }));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::EndFrame(ef) => {
                    *captured_end_frame_bg.lock().unwrap() = Some(ef);
                    let ok = Ok(RenderOkEnvelope::EndFrame(EndFrameOk {
                        in_flight_slots: Vec::new(),
                    }));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::DestroySwapchain(_) => {
                    let ok = Ok(RenderOkEnvelope::DestroySwapchain(DestroySwapchainOk));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::EndSession(_) => {
                    let ok = Ok(RenderOkEnvelope::EndSession(EndSessionOk));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::DestroySession(_) => {
                    let ok = Ok(RenderOkEnvelope::DestroySession(DestroySessionOk));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                _ => {}
            }
        }
    });

    let inst = {
        let _guard = ENV_SOCKET_LOCK.lock().unwrap();
        // SAFETY: serialized under ENV_SOCKET_LOCK in test process.
        unsafe { std::env::set_var(ENV_OPENXR_SOCKET, &sock_path) };
        let create_instance: pfn::CreateInstance =
            unsafe { load_fn(gipa, Instance::NULL, c"xrCreateInstance") };
        let ext = c"XR_MND_headless".as_ptr();
        let ci = InstanceCreateInfo {
            ty: InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: InstanceCreateFlags::EMPTY,
            application_info: ApplicationInfo {
                application_name: copy_name("pose-lock-test"),
                application_version: 1,
                engine_name: copy_name("pico-test"),
                engine_version: 1,
                api_version: CURRENT_API_VERSION,
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: 1,
            enabled_extension_names: &raw const ext,
        };
        let mut out = Instance::NULL;
        assert_eq!(
            unsafe { create_instance(&raw const ci, &raw mut out) },
            XrResult::SUCCESS
        );
        out
    };

    let get_system: pfn::GetSystem = unsafe { load_fn(gipa, inst, c"xrGetSystem") };
    let enum_views: pfn::EnumerateViewConfigurationViews =
        unsafe { load_fn(gipa, inst, c"xrEnumerateViewConfigurationViews") };
    let create_session: pfn::CreateSession = unsafe { load_fn(gipa, inst, c"xrCreateSession") };
    let begin_session: pfn::BeginSession = unsafe { load_fn(gipa, inst, c"xrBeginSession") };
    let create_ref_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let begin_frame: pfn::BeginFrame = unsafe { load_fn(gipa, inst, c"xrBeginFrame") };
    let locate_space: pfn::LocateSpace = unsafe { load_fn(gipa, inst, c"xrLocateSpace") };
    let locate_views: pfn::LocateViews = unsafe { load_fn(gipa, inst, c"xrLocateViews") };
    let destroy_space: pfn::DestroySpace = unsafe { load_fn(gipa, inst, c"xrDestroySpace") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

    let mut sys_id = SystemId::NULL;
    let sgi = SystemGetInfo {
        ty: SystemGetInfo::TYPE,
        next: ptr::null(),
        form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
    };
    assert_eq!(
        unsafe { get_system(inst, &raw const sgi, &raw mut sys_id) },
        XrResult::SUCCESS
    );

    // 1) 验证 LegendPlus 5184x5184 推荐分辨率与上限精确透传至 xrEnumerateViewConfigurationViews
    let mut vcv = [openxr_sys::ViewConfigurationView {
        ty: openxr_sys::ViewConfigurationView::TYPE,
        next: ptr::null_mut(),
        recommended_image_rect_width: 0,
        max_image_rect_width: 0,
        recommended_image_rect_height: 0,
        max_image_rect_height: 0,
        recommended_swapchain_sample_count: 0,
        max_swapchain_sample_count: 0,
    }; 2];
    let mut view_count = 0u32;
    assert_eq!(
        unsafe {
            enum_views(
                inst,
                sys_id,
                ViewConfigurationType::PRIMARY_STEREO,
                2,
                &raw mut view_count,
                vcv.as_mut_ptr(),
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(view_count, 2);
    for v in &vcv {
        assert_eq!(v.recommended_image_rect_width, 5184);
        assert_eq!(v.recommended_image_rect_height, 5184);
        assert_eq!(v.max_image_rect_width, 5184);
        assert_eq!(v.max_image_rect_height, 5184);
    }

    // 2) 验证 xrWaitFrame 锁定本帧位姿快照后，即使中途新网络包改写 SHM，同帧 xrLocateSpace / xrLocateViews 严格保持同一快照不撕裂
    let mut sess = Session::NULL;
    let sci = SessionCreateInfo {
        ty: SessionCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: SessionCreateFlags::EMPTY,
        system_id: sys_id,
    };
    assert_eq!(
        unsafe { create_session(inst, &raw const sci, &raw mut sess) },
        XrResult::SUCCESS
    );
    let sbi = SessionBeginInfo {
        ty: SessionBeginInfo::TYPE,
        next: ptr::null(),
        primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
    };
    assert_eq!(
        unsafe { begin_session(sess, &raw const sbi) },
        XrResult::SUCCESS
    );

    let mut stage_space = Space::NULL;
    let mut view_space = Space::NULL;
    for (rt, out_sp) in [
        (ReferenceSpaceType::STAGE, &raw mut stage_space),
        (ReferenceSpaceType::VIEW, &raw mut view_space),
    ] {
        let rci = ReferenceSpaceCreateInfo {
            ty: ReferenceSpaceCreateInfo::TYPE,
            next: ptr::null(),
            reference_space_type: rt,
            pose_in_reference_space: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { create_ref_space(sess, &raw const rci, out_sp) },
            XrResult::SUCCESS
        );
    }

    let frame_0 = PoseFrameData {
        sample_time: predicted_t,
        headset_timestamp_ns: 111_000_000,
        hmd: MotionPoseState {
            pose: Posef {
                orientation: IDENTITY_QUAT,
                position: Vec3f {
                    x: 0.25,
                    y: 1.60,
                    z: -0.10,
                },
            },
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
            flags: POSE_FLAGS_TRACKED,
        },
        ..PoseFrameData::default()
    };
    shm_writer.publish_pose(1, &frame_0);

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
    assert_eq!(unsafe { begin_frame(sess, ptr::null()) }, XrResult::SUCCESS);

    // 模拟渲染中途新一个 90Hz 网络包抵达改写 SHM (x 从 0.25 跳到 0.85)
    let mut frame_1 = frame_0;
    frame_1.headset_timestamp_ns = 122_111_111;
    frame_1.hmd.pose.position.x = 0.85;
    shm_writer.publish_pose(1, &frame_1);

    let mut loc = SpaceLocation {
        ty: SpaceLocation::TYPE,
        next: ptr::null_mut(),
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
    };
    assert_eq!(
        unsafe {
            locate_space(
                view_space,
                stage_space,
                fs.predicted_display_time,
                &raw mut loc,
            )
        },
        XrResult::SUCCESS
    );
    assert!(
        (loc.pose.position.x - 0.25).abs() < 1e-5,
        "same-frame xrLocateSpace must use snapshot locked at xrWaitFrame (0.25), got {}",
        loc.pose.position.x
    );

    let vli = ViewLocateInfo {
        ty: ViewLocateInfo::TYPE,
        next: ptr::null(),
        view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
        display_time: fs.predicted_display_time,
        space: stage_space,
    };
    let mut vs = ViewState {
        ty: ViewState::TYPE,
        next: ptr::null_mut(),
        view_state_flags: ViewStateFlags::EMPTY,
    };
    let mut views = [View {
        ty: View::TYPE,
        next: ptr::null_mut(),
        pose: identity_xr_pose(),
        fov: openxr_sys::Fovf::default(),
    }; 2];
    let mut vcnt = 0u32;
    assert_eq!(
        unsafe {
            locate_views(
                sess,
                &raw const vli,
                &raw mut vs,
                2,
                &raw mut vcnt,
                views.as_mut_ptr(),
            )
        },
        XrResult::SUCCESS
    );
    let mid_eye_x = 0.5 * (views[0].pose.position.x + views[1].pose.position.x);
    assert!(
        (mid_eye_x - 0.25).abs() < 1e-4,
        "same-frame xrLocateViews midpoint must match locked snapshot (0.25), got {mid_eye_x}"
    );

    // 3) 验证应用层在 XrCompositionLayerProjectionView.pose 中传入偏移位置与旋转翻转时，
    //    xrEndFrame 发出的 render_head_pose 仍严格采用 xrWaitFrame 锁定的物理 HMD 中心位姿与原始头显时间戳！
    let create_sc: pfn::CreateSwapchain = unsafe { load_fn(gipa, inst, c"xrCreateSwapchain") };
    let destroy_sc: pfn::DestroySwapchain = unsafe { load_fn(gipa, inst, c"xrDestroySwapchain") };
    let end_frame: pfn::EndFrame = unsafe { load_fn(gipa, inst, c"xrEndFrame") };

    let mut sc = openxr_sys::Swapchain::NULL;
    let scci = openxr_sys::SwapchainCreateInfo {
        ty: openxr_sys::SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: openxr_sys::SwapchainCreateFlags::EMPTY,
        usage_flags: openxr_sys::SwapchainUsageFlags::COLOR_ATTACHMENT,
        format: 43, // VK_FORMAT_R8G8B8A8_SRGB
        sample_count: 1,
        width: 5184,
        height: 5184,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };
    assert_eq!(
        unsafe { create_sc(sess, &raw const scci, &raw mut sc) },
        XrResult::SUCCESS
    );

    let sub_img = openxr_sys::SwapchainSubImage {
        swapchain: sc,
        image_rect: openxr_sys::Rect2Di {
            offset: openxr_sys::Offset2Di { x: 0, y: 0 },
            extent: openxr_sys::Extent2Di {
                width: 5184,
                height: 5184,
            },
        },
        image_array_index: 0,
    };
    let altered_pose_l = XrPosef {
        orientation: XrQuat {
            x: 0.0,
            y: 0.707_106_77,
            z: 0.0,
            w: -0.707_106_77,
        },
        position: XrVec3 {
            x: 9.0,
            y: -3.0,
            z: 4.0,
        },
    };
    let altered_pose_r = XrPosef {
        orientation: altered_pose_l.orientation,
        position: XrVec3 {
            x: 9.08,
            y: -3.0,
            z: 4.0,
        },
    };
    let fov_valid = openxr_sys::Fovf {
        angle_left: -0.8,
        angle_right: 0.8,
        angle_up: 0.8,
        angle_down: -0.8,
    };
    let proj_views = [
        openxr_sys::CompositionLayerProjectionView {
            ty: openxr_sys::CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: altered_pose_l,
            fov: fov_valid,
            sub_image: sub_img,
        },
        openxr_sys::CompositionLayerProjectionView {
            ty: openxr_sys::CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: altered_pose_r,
            fov: fov_valid,
            sub_image: sub_img,
        },
    ];
    let proj_layer = openxr_sys::CompositionLayerProjection {
        ty: openxr_sys::CompositionLayerProjection::TYPE,
        next: ptr::null(),
        layer_flags: openxr_sys::CompositionLayerFlags::EMPTY,
        space: stage_space,
        view_count: 2,
        views: proj_views.as_ptr(),
    };
    let layer_ptrs = [(&raw const proj_layer).cast::<openxr_sys::CompositionLayerBaseHeader>()];
    let fei = openxr_sys::FrameEndInfo {
        ty: openxr_sys::FrameEndInfo::TYPE,
        next: ptr::null(),
        display_time: fs.predicted_display_time,
        environment_blend_mode: openxr_sys::EnvironmentBlendMode::OPAQUE,
        layer_count: 1,
        layers: layer_ptrs.as_ptr(),
    };
    assert_eq!(
        unsafe { end_frame(sess, &raw const fei) },
        XrResult::SUCCESS
    );

    let ef_req = captured_end_frame
        .lock()
        .unwrap()
        .take()
        .expect("must capture EndFrameRequest");
    let head = ef_req.layers[0]
        .render_head_pose
        .expect("must populate render_head_pose");
    assert_eq!(head.hmd_timestamp_ns, 111_000_000);
    assert!((head.position_xyz[0] - 0.25).abs() < 1e-5);
    assert!((head.position_xyz[1] - 1.60).abs() < 1e-5);
    assert!((head.position_xyz[2] - (-0.10)).abs() < 1e-5);
    assert!((head.orientation_xyzw[0]).abs() < 1e-5);
    assert!((head.orientation_xyzw[1]).abs() < 1e-5);
    assert!((head.orientation_xyzw[2]).abs() < 1e-5);
    assert!((head.orientation_xyzw[3] - 1.0).abs() < 1e-5);

    assert_eq!(unsafe { destroy_sc(sc) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(view_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(stage_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
    drop(shm_writer);
    let _ = server_thread.join();
}

#[test]
fn local_space_applies_floor_height_offset_and_end_frame_reconstructs_world_height() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("local-floor-m2", 1);
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_MND_headless"])
        .expect("创建实例失败");
    let (_sys_id, sess) = create_headless_session(gipa, inst);

    let create_ref_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let create_sc: pfn::CreateSwapchain = unsafe { load_fn(gipa, inst, c"xrCreateSwapchain") };
    let acquire_sc: pfn::AcquireSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrAcquireSwapchainImage") };
    let wait_sc: pfn::WaitSwapchainImage = unsafe { load_fn(gipa, inst, c"xrWaitSwapchainImage") };
    let release_sc: pfn::ReleaseSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrReleaseSwapchainImage") };
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let begin_frame: pfn::BeginFrame = unsafe { load_fn(gipa, inst, c"xrBeginFrame") };
    let locate_space: pfn::LocateSpace = unsafe { load_fn(gipa, inst, c"xrLocateSpace") };
    let locate_views: pfn::LocateViews = unsafe { load_fn(gipa, inst, c"xrLocateViews") };
    let end_frame: pfn::EndFrame = unsafe { load_fn(gipa, inst, c"xrEndFrame") };
    let destroy_sc: pfn::DestroySwapchain = unsafe { load_fn(gipa, inst, c"xrDestroySwapchain") };
    let destroy_space: pfn::DestroySpace = unsafe { load_fn(gipa, inst, c"xrDestroySpace") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

    let mut local_space = Space::NULL;
    let mut stage_space = Space::NULL;
    let mut local_floor_space = Space::NULL;
    let mut view_space = Space::NULL;
    for (ref_ty, out) in [
        (ReferenceSpaceType::LOCAL, &mut local_space),
        (ReferenceSpaceType::STAGE, &mut stage_space),
        (ReferenceSpaceType::LOCAL_FLOOR, &mut local_floor_space),
        (ReferenceSpaceType::VIEW, &mut view_space),
    ] {
        let info = ReferenceSpaceCreateInfo {
            ty: ReferenceSpaceCreateInfo::TYPE,
            next: ptr::null(),
            reference_space_type: ref_ty,
            pose_in_reference_space: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { create_ref_space(sess, &raw const info, out) },
            XrResult::SUCCESS
        );
    }

    // M2：写入地面校准高度 floor_height_meters = 1.52m，HMD 世界高度 Y = 1.52m
    server.shm_writer.update_optical_config(
        1,
        &pico_ipc::shm::OpticalConfigData {
            floor_height_meters: 1.52,
            flags: pico_ipc::shm::OPTICAL_FLAG_FLOOR_HEIGHT_VALID,
            ..pico_ipc::shm::OpticalConfigData::default()
        },
    );
    let now = MonotonicNs::now();
    *server.control.next_wait_frame_time.lock().unwrap() = now;
    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: now,
            headset_timestamp_ns: 222_000_000,
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: IDENTITY_QUAT,
                    position: Vec3f {
                        x: 0.10,
                        y: 1.52,
                        z: -0.20,
                    },
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: Vec3f::default(),
                flags: POSE_FLAGS_TRACKED,
            },
            ..PoseFrameData::default()
        },
    );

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
    assert_eq!(unsafe { begin_frame(sess, ptr::null()) }, XrResult::SUCCESS);

    let query_y = |base: Space| -> f32 {
        let mut loc = SpaceLocation {
            ty: SpaceLocation::TYPE,
            next: ptr::null_mut(),
            location_flags: SpaceLocationFlags::EMPTY,
            pose: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { locate_space(view_space, base, fs.predicted_display_time, &raw mut loc) },
            XrResult::SUCCESS
        );
        loc.pose.position.y
    };
    assert!(
        query_y(local_space).abs() < 1e-5,
        "LOCAL 空间应将世界原点设在 +1.52m，使 HMD 相对 LOCAL 高度为 0.0m"
    );
    assert!(
        (query_y(stage_space) - 1.52).abs() < 1e-5,
        "STAGE 空间原点保持地面 0.0m，HMD 相对 STAGE 高度为 1.52m"
    );
    assert!(
        (query_y(local_floor_space) - 1.52).abs() < 1e-5,
        "LOCAL_FLOOR 空间原点保持地面 0.0m，HMD 相对 LOCAL_FLOOR 高度为 1.52m"
    );

    // 以 LOCAL 空间调用 xrLocateViews -> xrEndFrame，验证上报给服务端的世界系 render_head_pose 精确还原回 Y = 1.52m
    let mut vs = ViewState {
        ty: ViewState::TYPE,
        next: ptr::null_mut(),
        view_state_flags: ViewStateFlags::EMPTY,
    };
    let mut views = [View {
        ty: View::TYPE,
        next: ptr::null_mut(),
        pose: identity_xr_pose(),
        fov: openxr_sys::Fovf::default(),
    }; 2];
    let mut vcnt = 0u32;
    let vli = ViewLocateInfo {
        ty: ViewLocateInfo::TYPE,
        next: ptr::null(),
        view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
        display_time: fs.predicted_display_time,
        space: local_space,
    };
    assert_eq!(
        unsafe {
            locate_views(
                sess,
                &raw const vli,
                &raw mut vs,
                2,
                &raw mut vcnt,
                views.as_mut_ptr(),
            )
        },
        XrResult::SUCCESS
    );
    assert!(views[0].pose.position.y.abs() < 1e-5);
    assert!(views[1].pose.position.y.abs() < 1e-5);

    let sc_info = openxr_sys::SwapchainCreateInfo {
        ty: openxr_sys::SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: openxr_sys::SwapchainCreateFlags::EMPTY,
        usage_flags: openxr_sys::SwapchainUsageFlags::COLOR_ATTACHMENT,
        format: 43,
        sample_count: 1,
        width: 512,
        height: 512,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };
    let mut sc = openxr_sys::Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sc_info, &raw mut sc) },
        XrResult::SUCCESS
    );
    let mut idx = 0u32;
    assert_eq!(
        unsafe { acquire_sc(sc, ptr::null(), &raw mut idx) },
        XrResult::SUCCESS
    );
    let wi = openxr_sys::SwapchainImageWaitInfo {
        ty: openxr_sys::SwapchainImageWaitInfo::TYPE,
        next: ptr::null(),
        timeout: Duration::from_nanos(10_000_000),
    };
    assert_eq!(unsafe { wait_sc(sc, &raw const wi) }, XrResult::SUCCESS);
    assert_eq!(unsafe { release_sc(sc, ptr::null()) }, XrResult::SUCCESS);

    let sub_img = openxr_sys::SwapchainSubImage {
        swapchain: sc,
        image_rect: openxr_sys::Rect2Di {
            offset: openxr_sys::Offset2Di { x: 0, y: 0 },
            extent: openxr_sys::Extent2Di {
                width: 512,
                height: 512,
            },
        },
        image_array_index: 0,
    };
    let proj_views = [
        openxr_sys::CompositionLayerProjectionView {
            ty: openxr_sys::CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: views[0].pose,
            fov: views[0].fov,
            sub_image: sub_img,
        },
        openxr_sys::CompositionLayerProjectionView {
            ty: openxr_sys::CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: views[1].pose,
            fov: views[1].fov,
            sub_image: sub_img,
        },
    ];
    let proj_layer = openxr_sys::CompositionLayerProjection {
        ty: openxr_sys::CompositionLayerProjection::TYPE,
        next: ptr::null(),
        layer_flags: openxr_sys::CompositionLayerFlags::EMPTY,
        space: local_space,
        view_count: 2,
        views: proj_views.as_ptr(),
    };
    let layer_ptr = (&raw const proj_layer).cast::<openxr_sys::CompositionLayerBaseHeader>();
    let fei = openxr_sys::FrameEndInfo {
        ty: openxr_sys::FrameEndInfo::TYPE,
        next: ptr::null(),
        display_time: fs.predicted_display_time,
        environment_blend_mode: openxr_sys::EnvironmentBlendMode::OPAQUE,
        layer_count: 1,
        layers: &raw const layer_ptr,
    };
    assert_eq!(
        unsafe { end_frame(sess, &raw const fei) },
        XrResult::SUCCESS
    );

    let ef_req = server
        .control
        .last_end_frame
        .lock()
        .unwrap()
        .take()
        .expect("must capture EndFrameRequest");
    let head = ef_req.layers[0]
        .render_head_pose
        .expect("must reconstruct world render_head_pose");
    assert!(
        (head.position_xyz[1] - 1.52).abs() < 1e-5,
        "以 LOCAL 提交 xrEndFrame 必须将层高 +1.52m 还原回世界系，实际={:?}",
        head.position_xyz
    );

    assert_eq!(unsafe { destroy_sc(sc) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(view_space) }, XrResult::SUCCESS);
    assert_eq!(
        unsafe { destroy_space(local_floor_space) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { destroy_space(stage_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(local_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}
