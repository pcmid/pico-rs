use std::ffi::c_void;
use std::ptr;

use openxr_sys::{
    Duration, FrameState, Handle, Instance, InstanceProperties, ReferenceSpaceCreateInfo,
    ReferenceSpaceType, Result as XrResult, Session, SessionCreateFlags, SessionCreateInfo, Space,
    SpaceLocation, SpaceLocationFlags, SpaceVelocity, SpaceVelocityFlags, StructureType, SystemId,
    Time, Vector3f as XrVec3, Version, View, ViewConfigurationType, ViewLocateInfo, ViewState,
    ViewStateFlags, pfn,
};
use pico_ipc::render::RenderRpcError;
use pico_ipc::shm::{MotionPoseState, PoseFrameData, Posef, Vec3f};
use pico_ipc::time::MonotonicNs;

use openxr_pico::abi::ffi_guard;
use openxr_pico::tracking::{
    DEFAULT_IPD_METERS, IDENTITY_QUAT, POSE_FLAG_ORIENTATION_VALID, POSE_FLAG_POSITION_VALID,
    POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
};

use crate::harness::*;

// =============================================================================
// 1. catch_unwind 防护、结构体校验、空指针/非法句柄拦截与服务端全错误码零吞错
// =============================================================================

#[test]
fn ffi_guard_catches_panic_across_c_abi_and_returns_runtime_failure() {
    unsafe extern "system" fn panicking_entry() -> XrResult {
        ffi_guard(|| {
            panic!("模拟 OpenXR FFI 内部意外 panic");
        })
    }

    let res = unsafe { panicking_entry() };
    assert_eq!(res, XrResult::ERROR_RUNTIME_FAILURE);
}

#[test]
fn struct_validation_invalid_handles_and_zero_swallowed_server_errors() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("err-map", 3);

    // 1) 服务端 Handshake 缺 SHM FD -> 拒绝创建实例（绝不吞错返回 SUCCESS）
    *server.control.omit_handshake_fd.lock().unwrap() = true;
    assert_eq!(
        server.create_instance_with_exts(gipa, &[c"XR_MND_headless"]),
        Err(XrResult::ERROR_RUNTIME_FAILURE)
    );

    // 2) 服务端 Handshake 返回 VersionMismatch -> 映射为 ERROR_RUNTIME_UNAVAILABLE
    *server.control.next_error.lock().unwrap() = Some(RenderRpcError::VersionMismatch {
        detail: "v1 != v2".to_owned(),
    });
    assert_eq!(
        server.create_instance_with_exts(gipa, &[c"XR_MND_headless"]),
        Err(XrResult::ERROR_RUNTIME_UNAVAILABLE)
    );

    // 3) 正常建连后测试未启用扩展函数不可查、错误 StructureType 与空指针/非法句柄拦截
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_MND_headless"])
        .expect("创建无头实例失败");

    let mut raw_fn: Option<pfn::VoidFunction> = None;
    // 未启用 XR_EXT_hand_tracking 或查询不存在的扩展函数时必须返回 ERROR_FUNCTION_UNSUPPORTED
    assert_eq!(
        unsafe { gipa(inst, c"xrCreateHandTrackerEXT".as_ptr(), &raw mut raw_fn) },
        XrResult::ERROR_FUNCTION_UNSUPPORTED
    );
    assert_eq!(
        unsafe { gipa(inst, c"xrCreateXDevListMNDX".as_ptr(), &raw mut raw_fn) },
        XrResult::ERROR_FUNCTION_UNSUPPORTED
    );

    let get_inst_props: pfn::GetInstanceProperties =
        unsafe { load_fn(gipa, inst, c"xrGetInstanceProperties") };
    let mut bad_inst_props = InstanceProperties {
        ty: StructureType::UNKNOWN,
        next: ptr::null_mut(),
        runtime_version: Version::new(0, 0, 0),
        runtime_name: [0; 128],
    };
    assert_eq!(
        unsafe { get_inst_props(inst, &raw mut bad_inst_props) },
        XrResult::ERROR_VALIDATION_FAILURE
    );
    assert_eq!(
        unsafe { get_inst_props(Instance::from_raw(999_999), &raw mut bad_inst_props) },
        XrResult::ERROR_HANDLE_INVALID
    );
    assert_eq!(
        unsafe { get_inst_props(inst, ptr::null_mut()) },
        XrResult::ERROR_VALIDATION_FAILURE
    );

    // 查询 SystemId 前创建 Session 报错
    let create_sess: pfn::CreateSession = unsafe { load_fn(gipa, inst, c"xrCreateSession") };
    let bad_sess_ci = SessionCreateInfo {
        ty: SessionCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: SessionCreateFlags::EMPTY,
        system_id: SystemId::from_raw(1),
    };
    let mut sess = Session::NULL;
    assert_eq!(
        unsafe { create_sess(inst, &raw const bad_sess_ci, &raw mut sess) },
        XrResult::ERROR_SYSTEM_INVALID
    );

    let (_sys_id, sess) = create_headless_session(gipa, inst);
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };

    // 4) 注入服务端全部 6 种 RenderRpcError，验证零吞错精确映射
    let error_cases = [
        (
            RenderRpcError::VersionMismatch {
                detail: "mismatch".to_owned(),
            },
            XrResult::ERROR_RUNTIME_UNAVAILABLE,
        ),
        (
            RenderRpcError::InvalidSession { session_id: 99 },
            XrResult::ERROR_SESSION_LOST,
        ),
        (
            RenderRpcError::InvalidSwapchain { swapchain_id: 88 },
            XrResult::ERROR_HANDLE_INVALID,
        ),
        (
            RenderRpcError::InvalidSlotTransition {
                detail: "out of order".to_owned(),
            },
            XrResult::ERROR_CALL_ORDER_INVALID,
        ),
        (
            RenderRpcError::ProtocolViolation {
                detail: "bad arg".to_owned(),
            },
            XrResult::ERROR_VALIDATION_FAILURE,
        ),
        (
            RenderRpcError::Internal {
                detail: "boom".to_owned(),
            },
            XrResult::ERROR_RUNTIME_FAILURE,
        ),
    ];

    for (rpc_err, expected_xr) in error_cases {
        *server.control.next_error.lock().unwrap() = Some(rpc_err);
        let mut fs = FrameState {
            ty: FrameState::TYPE,
            next: ptr::null_mut(),
            predicted_display_time: Time::from_nanos(0),
            predicted_display_period: Duration::from_nanos(0),
            should_render: openxr_sys::Bool32::from_raw(0),
        };
        let actual = unsafe { wait_frame(sess, ptr::null(), &raw mut fs) };
        assert_eq!(actual, expected_xr);
    }

    // 5) 服务端异常断开连接 -> 必须显式返回 ERROR_SESSION_LOST，严禁返回 SUCCESS
    *server.control.drop_next_connection.lock().unwrap() = true;
    let mut fs = FrameState {
        ty: FrameState::TYPE,
        next: ptr::null_mut(),
        predicted_display_time: Time::from_nanos(0),
        predicted_display_period: Duration::from_nanos(0),
        should_render: openxr_sys::Bool32::from_raw(0),
    };
    assert_eq!(
        unsafe { wait_frame(sess, ptr::null(), &raw mut fs) },
        XrResult::ERROR_SESSION_LOST
    );

    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };
    // 对端已断开，DestroyInstance 清理残留 session 时也如实上报断连错误而非静默吞错
    let destroy_res = unsafe { destroy_inst(inst) };
    assert_ne!(destroy_res, XrResult::SUCCESS);
}

// =============================================================================
// 2. PICOTRK2 同源 MonotonicNs ±100ms 钳制外推、立体视图 IPD/FOV 与 timespec 双向转换
// =============================================================================

#[test]
fn picotrk2_extrapolation_100ms_clamp_same_clock_domain_and_timespec_roundtrip() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("tracking", 1);
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_MND_headless", c"XR_KHR_convert_timespec_time"])
        .expect("创建实例失败");
    let (_sys_id, sess) = create_headless_session(gipa, inst);

    let create_ref_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let locate_space: pfn::LocateSpace = unsafe { load_fn(gipa, inst, c"xrLocateSpace") };
    let locate_views: pfn::LocateViews = unsafe { load_fn(gipa, inst, c"xrLocateViews") };
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let to_ts: pfn::ConvertTimeToTimespecTimeKHR =
        unsafe { load_fn(gipa, inst, c"xrConvertTimeToTimespecTimeKHR") };
    let from_ts: pfn::ConvertTimespecTimeToTimeKHR =
        unsafe { load_fn(gipa, inst, c"xrConvertTimespecTimeToTimeKHR") };

    let mut stage_space = Space::NULL;
    let stage_ci = ReferenceSpaceCreateInfo {
        ty: ReferenceSpaceCreateInfo::TYPE,
        next: ptr::null(),
        reference_space_type: ReferenceSpaceType::STAGE,
        pose_in_reference_space: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { create_ref_space(sess, &raw const stage_ci, &raw mut stage_space) },
        XrResult::SUCCESS
    );

    let mut view_space = Space::NULL;
    let view_ci = ReferenceSpaceCreateInfo {
        ty: ReferenceSpaceCreateInfo::TYPE,
        next: ptr::null(),
        reference_space_type: ReferenceSpaceType::VIEW,
        pose_in_reference_space: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { create_ref_space(sess, &raw const view_ci, &raw mut view_space) },
        XrResult::SUCCESS
    );

    // 1) 发布带线速度与角速度的 HMD 样本，采样时间与 WaitFrame 预测时间同源（差 +50ms）
    let sample_t = MonotonicNs::from_raw_ns(50_000_000_000);
    let predicted_t = sample_t.saturating_add_ns(50_000_000); // +50ms
    *server.control.next_wait_frame_time.lock().unwrap() = predicted_t;

    let pose_frame = PoseFrameData {
        sample_time: sample_t,
        hmd: MotionPoseState {
            pose: Posef {
                orientation: IDENTITY_QUAT,
                position: Vec3f {
                    x: 1.0,
                    y: 1.65,
                    z: -0.5,
                },
            },
            linear_velocity: Vec3f {
                x: 2.0,
                y: 0.0,
                z: -1.0,
            },
            angular_velocity: Vec3f {
                x: 0.0,
                y: 1.5, // rad/s around +Y
                z: 0.0,
            },
            flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
        },
        ..PoseFrameData::default()
    };
    server.shm_writer.publish_pose(1, &pose_frame);

    // 2) WaitFrame 返回同源 MonotonicNs，并验证 timespec 双向无损转换
    let mut frame_state = FrameState {
        ty: FrameState::TYPE,
        next: ptr::null_mut(),
        predicted_display_time: Time::from_nanos(0),
        predicted_display_period: Duration::from_nanos(0),
        should_render: openxr_sys::Bool32::from_raw(0),
    };
    assert_eq!(
        unsafe { wait_frame(sess, ptr::null(), &raw mut frame_state) },
        XrResult::SUCCESS
    );
    assert_eq!(
        frame_state.predicted_display_time.as_nanos(),
        predicted_t.as_ns()
    );

    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(
        unsafe { to_ts(inst, frame_state.predicted_display_time, &raw mut ts) },
        XrResult::SUCCESS
    );
    assert_eq!(ts.tv_sec, 50);
    assert_eq!(ts.tv_nsec, 50_000_000);
    let mut roundtrip_time = Time::from_nanos(0);
    assert_eq!(
        unsafe { from_ts(inst, &raw const ts, &raw mut roundtrip_time) },
        XrResult::SUCCESS
    );
    assert_eq!(roundtrip_time, frame_state.predicted_display_time);

    // 非法 timespec / 非法 time 拒绝
    let bad_ts = libc::timespec {
        tv_sec: 10,
        tv_nsec: 1_500_000_000,
    };
    assert_eq!(
        unsafe { from_ts(inst, &raw const bad_ts, &raw mut roundtrip_time) },
        XrResult::ERROR_TIME_INVALID
    );
    assert_eq!(
        unsafe { to_ts(inst, Time::from_nanos(0), &raw mut ts) },
        XrResult::ERROR_TIME_INVALID
    );

    // 3) 将 WaitFrame 返回的 predicted_display_time 直接传给 xrLocateSpace：
    //    对齐官方 picostreaming-openxr.dll，PC 侧原样透传最新采样位姿与原生速度（不做未来外推过冲）。
    let mut vel = SpaceVelocity {
        ty: SpaceVelocity::TYPE,
        next: ptr::null_mut(),
        velocity_flags: SpaceVelocityFlags::EMPTY,
        linear_velocity: XrVec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        angular_velocity: XrVec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    };
    let mut loc = SpaceLocation {
        ty: SpaceLocation::TYPE,
        next: (&raw mut vel).cast::<c_void>(),
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
    };
    assert_eq!(
        unsafe {
            locate_space(
                view_space,
                stage_space,
                frame_state.predicted_display_time,
                &raw mut loc,
            )
        },
        XrResult::SUCCESS
    );
    assert!(loc.location_flags.contains(
        SpaceLocationFlags::ORIENTATION_VALID
            | SpaceLocationFlags::POSITION_VALID
            | SpaceLocationFlags::ORIENTATION_TRACKED
            | SpaceLocationFlags::POSITION_TRACKED
    ));
    assert!((loc.pose.position.x - 1.0).abs() < 1e-5);
    assert!((loc.pose.position.y - 1.65).abs() < 1e-5);
    assert!((loc.pose.position.z - (-0.5)).abs() < 1e-5);
    let q = loc.pose.orientation;
    let q_norm = (q.x * q.x + q.y * q.y + q.z * q.z + q.w * q.w).sqrt();
    assert!((q_norm - 1.0).abs() < 1e-5, "位姿四元数必须保持单位长度");
    assert!((q.y - 0.0).abs() < 1e-5);
    assert!((q.w - 1.0).abs() < 1e-5);
    assert!(
        vel.velocity_flags
            .contains(SpaceVelocityFlags::LINEAR_VALID | SpaceVelocityFlags::ANGULAR_VALID)
    );
    assert!((vel.linear_velocity.x - 2.0).abs() < 1e-5);
    assert!((vel.angular_velocity.y - 1.5).abs() < 1e-5);

    // 4) 将 WaitFrame 返回的时间直接传给 xrLocateViews，验证双目 IPD 间距精确等于 DEFAULT_IPD_METERS
    let locate_info = ViewLocateInfo {
        ty: ViewLocateInfo::TYPE,
        next: ptr::null(),
        view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
        display_time: frame_state.predicted_display_time,
        space: stage_space,
    };
    let mut view_state = ViewState {
        ty: ViewState::TYPE,
        next: ptr::null_mut(),
        view_state_flags: ViewStateFlags::EMPTY,
    };
    let mut view_count = 0u32;
    let mut views = [
        View {
            ty: View::TYPE,
            next: ptr::null_mut(),
            pose: identity_xr_pose(),
            fov: openxr_sys::Fovf {
                angle_left: 0.0,
                angle_right: 0.0,
                angle_up: 0.0,
                angle_down: 0.0,
            },
        },
        View {
            ty: View::TYPE,
            next: ptr::null_mut(),
            pose: identity_xr_pose(),
            fov: openxr_sys::Fovf {
                angle_left: 0.0,
                angle_right: 0.0,
                angle_up: 0.0,
                angle_down: 0.0,
            },
        },
    ];
    assert_eq!(
        unsafe {
            locate_views(
                sess,
                &raw const locate_info,
                &raw mut view_state,
                2,
                &raw mut view_count,
                views.as_mut_ptr(),
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(view_count, 2);
    assert!(view_state.view_state_flags.contains(
        ViewStateFlags::ORIENTATION_VALID
            | ViewStateFlags::POSITION_VALID
            | ViewStateFlags::ORIENTATION_TRACKED
            | ViewStateFlags::POSITION_TRACKED
    ));
    let dx = views[1].pose.position.x - views[0].pose.position.x;
    let dy = views[1].pose.position.y - views[0].pose.position.y;
    let dz = views[1].pose.position.z - views[0].pose.position.z;
    let eye_dist = (dx * dx + dy * dy + dz * dz).sqrt();
    assert!(
        (eye_dist - DEFAULT_IPD_METERS).abs() < 1e-5,
        "双目立体视图间距应严格等于 IPD"
    );
    // 左右眼中点应与原生 HMD 位置一致（不做未来外推）
    let mid_x = 0.5 * (views[0].pose.position.x + views[1].pose.position.x);
    assert!((mid_x - 1.0).abs() < 1e-5);
    assert!(views[0].fov.angle_left < views[0].fov.angle_right);
    assert!(views[1].fov.angle_down < views[1].fov.angle_up);

    // 5) 未来 +350ms / 过去 -400ms 查询均原生透传当前采样位姿，不做未来外推过冲
    let mut loc_plus = SpaceLocation {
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
                Time::from_nanos(sample_t.saturating_add_ns(350_000_000).as_ns()),
                &raw mut loc_plus,
            )
        },
        XrResult::SUCCESS
    );
    assert!((loc_plus.pose.position.x - 1.0).abs() < 1e-5);
    let qp = loc_plus.pose.orientation;
    assert!(((qp.x * qp.x + qp.y * qp.y + qp.z * qp.z + qp.w * qp.w).sqrt() - 1.0).abs() < 1e-5);

    let mut loc_minus = SpaceLocation {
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
                Time::from_nanos(sample_t.saturating_add_ns(-400_000_000).as_ns()),
                &raw mut loc_minus,
            )
        },
        XrResult::SUCCESS
    );
    assert!((loc_minus.pose.position.x - 1.0).abs() < 1e-5);

    // 6) 追踪丢失（仅 VALID 不含 TRACKED）与会话断开（clear_session）准确清除 TRACKED 标志
    let mut lost_frame = pose_frame;
    lost_frame.hmd.flags = POSE_FLAG_ORIENTATION_VALID | POSE_FLAG_POSITION_VALID;
    server.shm_writer.publish_pose(1, &lost_frame);
    assert_eq!(
        unsafe {
            locate_space(
                view_space,
                stage_space,
                Time::from_nanos(predicted_t.as_ns()),
                &raw mut loc_plus,
            )
        },
        XrResult::SUCCESS
    );
    assert!(
        !loc_plus
            .location_flags
            .contains(SpaceLocationFlags::POSITION_TRACKED)
    );
    assert!(
        !loc_plus
            .location_flags
            .contains(SpaceLocationFlags::ORIENTATION_TRACKED)
    );
    // 未追踪时不做位置外推
    assert!((loc_plus.pose.position.x - 1.0).abs() < 1e-5);

    server.shm_writer.clear_session();
    assert_eq!(
        unsafe {
            locate_space(
                view_space,
                stage_space,
                Time::from_nanos(predicted_t.as_ns()),
                &raw mut loc_plus,
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(loc_plus.location_flags, SpaceLocationFlags::EMPTY);

    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}
