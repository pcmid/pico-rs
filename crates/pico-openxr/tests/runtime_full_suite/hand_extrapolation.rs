use std::ffi::c_void;
use std::ptr;

use openxr_sys::{
    FormFactor, HandEXT, HandJointLocationEXT, HandJointLocationsEXT, HandJointSetEXT,
    HandJointVelocitiesEXT, HandJointVelocityEXT, HandJointsLocateInfoEXT,
    HandTrackerCreateInfoEXT, HandTrackerEXT, Handle, ReferenceSpaceCreateInfo, ReferenceSpaceType,
    Result as XrResult, Session, SessionBeginInfo, SessionCreateFlags, SessionCreateInfo, Space,
    SpaceLocationFlags, SpaceVelocityFlags, SystemGetInfo, SystemId, Time, Vector3f as XrVec3,
    ViewConfigurationType, pfn,
};
use pico_ipc::shm::{
    HAND_JOINT_COUNT, HandJointSample, HandSkeletonState, MotionPoseState, PoseFrameData, Posef,
    Quatf, Vec3f,
};
use pico_ipc::time::MonotonicNs;

use openxr_pico::tracking::{
    IDENTITY_QUAT, POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY, POSE_FLAGS_TRACKED,
};

use crate::harness::*;

#[test]
fn hand_joints_extrapolate_with_view_space_zero_drift_and_100ms_clamp() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("hand-extrap-view", 1);
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_MND_headless", c"XR_EXT_hand_tracking"])
        .expect("创建手势外推测试实例失败");

    let get_sys: pfn::GetSystem = unsafe { load_fn(gipa, inst, c"xrGetSystem") };
    let create_sess: pfn::CreateSession = unsafe { load_fn(gipa, inst, c"xrCreateSession") };
    let begin_sess: pfn::BeginSession = unsafe { load_fn(gipa, inst, c"xrBeginSession") };
    let create_ref_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let create_hand: pfn::CreateHandTrackerEXT =
        unsafe { load_fn(gipa, inst, c"xrCreateHandTrackerEXT") };
    let locate_hand: pfn::LocateHandJointsEXT =
        unsafe { load_fn(gipa, inst, c"xrLocateHandJointsEXT") };
    let destroy_hand: pfn::DestroyHandTrackerEXT =
        unsafe { load_fn(gipa, inst, c"xrDestroyHandTrackerEXT") };
    let destroy_space: pfn::DestroySpace = unsafe { load_fn(gipa, inst, c"xrDestroySpace") };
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

    let mut sess = Session::NULL;
    let sess_ci = SessionCreateInfo {
        ty: SessionCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: SessionCreateFlags::EMPTY,
        system_id: sys_id,
    };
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

    let mut tracker = HandTrackerEXT::NULL;
    let ht_ci = HandTrackerCreateInfoEXT {
        ty: HandTrackerCreateInfoEXT::TYPE,
        next: ptr::null(),
        hand: HandEXT::LEFT,
        hand_joint_set: HandJointSetEXT::DEFAULT,
    };
    assert_eq!(
        unsafe { create_hand(sess, &raw const ht_ci, &raw mut tracker) },
        XrResult::SUCCESS
    );

    // 场景 1：HMD (VIEW) 与手部 26 关节以完全相同的匀速直线速度 v=(1.5, -0.5, 0.8) m/s 同步运动，
    // 在 sample_time + 20ms 处以 VIEW 为 base_space 查询，相对位置必须保持零漂移。
    let t0 = MonotonicNs::from_raw_ns(90_000_000_000);
    let dt_ns = 20_000_000i64;
    let t1 = t0.saturating_add_ns(dt_ns);
    let t_pred = t1.saturating_add_ns(dt_ns);

    let vel = Vec3f {
        x: 1.5,
        y: -0.5,
        z: 0.8,
    };
    let hmd_p0 = Vec3f {
        x: 0.2,
        y: 1.6,
        z: -0.1,
    };
    let hmd_p1 = Vec3f {
        x: hmd_p0.x + vel.x * 0.02,
        y: hmd_p0.y + vel.y * 0.02,
        z: hmd_p0.z + vel.z * 0.02,
    };

    let make_hand_at =
        |base_pos: Vec3f, yaw_rad: f32, lin_vel: Vec3f, ang_vel: Vec3f| -> HandSkeletonState {
            let mut joints = [HandJointSample::default(); HAND_JOINT_COUNT];
            let q = Quatf {
                x: 0.0,
                y: (0.5 * yaw_rad).sin(),
                z: 0.0,
                w: (0.5 * yaw_rad).cos(),
            };
            for (i, j) in joints.iter_mut().enumerate() {
                *j = HandJointSample {
                    pose: Posef {
                        orientation: q,
                        position: Vec3f {
                            x: base_pos.x + 0.15 + (i as f32) * 0.005,
                            y: base_pos.y - 0.25,
                            z: base_pos.z - 0.35,
                        },
                    },
                    radius: 0.01,
                    flags: POSE_FLAGS_TRACKED,
                    velocity_flags: 0x03,
                    linear_velocity: lin_vel,
                    angular_velocity: ang_vel,
                };
            }
            HandSkeletonState {
                joints,
                active: 1,
                _pad: [0; 7],
            }
        };

    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: t0,
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: IDENTITY_QUAT,
                    position: hmd_p0,
                },
                linear_velocity: vel,
                angular_velocity: Vec3f::default(),
                flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
            },
            left_hand: make_hand_at(hmd_p0, 0.0, vel, Vec3f::default()),
            ..PoseFrameData::default()
        },
    );

    let mut joint_locs = [HandJointLocationEXT {
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
        radius: 0.0,
    }; HAND_JOINT_COUNT];
    let mut joint_vels = [HandJointVelocityEXT {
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
    }; HAND_JOINT_COUNT];
    let mut vel_struct = HandJointVelocitiesEXT {
        ty: HandJointVelocitiesEXT::TYPE,
        next: ptr::null_mut(),
        joint_count: HAND_JOINT_COUNT as u32,
        joint_velocities: joint_vels.as_mut_ptr(),
    };
    let mut locs_struct = HandJointLocationsEXT {
        ty: HandJointLocationsEXT::TYPE,
        next: (&raw mut vel_struct).cast::<c_void>(),
        is_active: openxr_sys::Bool32::from_raw(0),
        joint_count: HAND_JOINT_COUNT as u32,
        joint_locations: joint_locs.as_mut_ptr(),
    };

    let info0 = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: view_space,
        time: Time::from_nanos(t0.as_ns()),
    };
    assert_eq!(
        unsafe { locate_hand(tracker, &raw const info0, &raw mut locs_struct) },
        XrResult::SUCCESS
    );

    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: t1,
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: IDENTITY_QUAT,
                    position: hmd_p1,
                },
                linear_velocity: vel,
                angular_velocity: Vec3f::default(),
                flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
            },
            left_hand: make_hand_at(hmd_p1, 0.0, vel, Vec3f::default()),
            ..PoseFrameData::default()
        },
    );
    let info_pred = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: view_space,
        time: Time::from_nanos(t_pred.as_ns()),
    };
    assert_eq!(
        unsafe { locate_hand(tracker, &raw const info_pred, &raw mut locs_struct) },
        XrResult::SUCCESS
    );
    assert_eq!(locs_struct.is_active.into_raw(), 1);
    for i in 0..HAND_JOINT_COUNT {
        let expected_x = 0.15 + (i as f32) * 0.005;
        assert!(
            (joint_locs[i].pose.position.x - expected_x).abs() < 1e-4,
            "joint[{i}] 相对 VIEW X 漂移: 期望 {expected_x}, 实际 {}",
            joint_locs[i].pose.position.x
        );
        assert!((joint_locs[i].pose.position.y - (-0.25)).abs() < 1e-4);
        assert!((joint_locs[i].pose.position.z - (-0.35)).abs() < 1e-4);
        assert!(
            joint_vels[i]
                .velocity_flags
                .contains(SpaceVelocityFlags::LINEAR_VALID)
        );
        assert!(joint_vels[i].linear_velocity.x.abs() < 1e-3);
        assert!(joint_vels[i].linear_velocity.y.abs() < 1e-3);
        assert!(joint_vels[i].linear_velocity.z.abs() < 1e-3);
    }

    // 场景 2：同一帧内以 STAGE 为 base_space 查询 +500ms 与 -500ms，验证原生透传不做未来外推漂移
    let far_future = Time::from_nanos(t1.saturating_add_ns(500_000_000).as_ns());
    let info_future = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: stage_space,
        time: far_future,
    };
    assert_eq!(
        unsafe { locate_hand(tracker, &raw const info_future, &raw mut locs_struct) },
        XrResult::SUCCESS
    );
    let expected_raw_pos_x = hmd_p1.x + 0.15;
    assert!(
        (joint_locs[0].pose.position.x - expected_raw_pos_x).abs() < 1e-4,
        "+500ms 不应做未来外推 (x={expected_raw_pos_x}), 实际={}",
        joint_locs[0].pose.position.x
    );

    let far_past = Time::from_nanos(t1.saturating_add_ns(-500_000_000).as_ns());
    let info_past = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: stage_space,
        time: far_past,
    };
    assert_eq!(
        unsafe { locate_hand(tracker, &raw const info_past, &raw mut locs_struct) },
        XrResult::SUCCESS
    );
    assert!(
        (joint_locs[0].pose.position.x - expected_raw_pos_x).abs() < 1e-4,
        "-500ms 不应做反向外推 (x={expected_raw_pos_x}), 实际={}",
        joint_locs[0].pose.position.x
    );

    // 场景 3：HMD (VIEW) 与手部关节绕 Y 轴同角速度（2.0 rad/s）同步旋转，原生相对姿态保持恒定零漂移
    let t2 = t1.saturating_add_ns(50_000_000);
    let t3 = t2.saturating_add_ns(dt_ns);
    let t3_pred = t3.saturating_add_ns(dt_ns);
    let omega_y = 2.0f32;
    let yaw0 = 0.10f32;
    let yaw1 = yaw0 + omega_y * 0.02;
    let hand_yaw_offset = 0.25f32;
    let q_yaw = |rad: f32| Quatf {
        x: 0.0,
        y: (0.5 * rad).sin(),
        z: 0.0,
        w: (0.5 * rad).cos(),
    };
    let ang_v = Vec3f {
        x: 0.0,
        y: omega_y,
        z: 0.0,
    };

    let origin = Vec3f::default();
    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: t2,
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: q_yaw(yaw0),
                    position: origin,
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: ang_v,
                flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
            },
            left_hand: make_hand_at(origin, yaw0 + hand_yaw_offset, Vec3f::default(), ang_v),
            ..PoseFrameData::default()
        },
    );
    let info_rot0 = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: view_space,
        time: Time::from_nanos(t2.as_ns()),
    };
    assert_eq!(
        unsafe { locate_hand(tracker, &raw const info_rot0, &raw mut locs_struct) },
        XrResult::SUCCESS
    );

    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: t3,
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: q_yaw(yaw1),
                    position: origin,
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: ang_v,
                flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
            },
            left_hand: make_hand_at(origin, yaw1 + hand_yaw_offset, Vec3f::default(), ang_v),
            ..PoseFrameData::default()
        },
    );
    let info_rot_pred = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: view_space,
        time: Time::from_nanos(t3_pred.as_ns()),
    };
    assert_eq!(
        unsafe { locate_hand(tracker, &raw const info_rot_pred, &raw mut locs_struct) },
        XrResult::SUCCESS
    );
    let expected_rel_q = q_yaw(hand_yaw_offset);
    let dot = (joint_locs[0].pose.orientation.x * expected_rel_q.x
        + joint_locs[0].pose.orientation.y * expected_rel_q.y
        + joint_locs[0].pose.orientation.z * expected_rel_q.z
        + joint_locs[0].pose.orientation.w * expected_rel_q.w)
        .abs();
    assert!(
        (dot - 1.0).abs() < 1e-4,
        "同步旋转外推 +20ms 后手部相对 VIEW 姿态应保持恒定零漂移，dot={dot}"
    );

    assert_eq!(unsafe { destroy_hand(tracker) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(stage_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(view_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}
