use std::ffi::{CString, c_void};
use std::ptr;

use openxr_sys::{
    Action, ActionCreateInfo, ActionSet, ActionSetCreateInfo, ActionSpaceCreateInfo,
    ActionSuggestedBinding, ActionType, EyeGazeSampleTimeEXT, HandEXT, HandJointLocationEXT,
    HandJointLocationsEXT, HandJointSetEXT, HandJointVelocitiesEXT, HandJointVelocityEXT,
    HandJointsLocateInfoEXT, HandTrackerCreateInfoEXT, HandTrackerEXT, Handle,
    InteractionProfileSuggestedBinding, Path as XrPath, ReferenceSpaceCreateInfo,
    ReferenceSpaceType, Result as XrResult, SessionActionSetsAttachInfo, Space, SpaceLocation,
    SpaceLocationFlags, SpaceVelocityFlags, SystemEyeGazeInteractionPropertiesEXT,
    SystemHandTrackingPropertiesEXT, SystemId, SystemProperties, Time, Vector3f as XrVec3, pfn,
};
use pico_ipc::shm::{
    ControllerInputState, EyeGazeState, HAND_JOINT_COUNT, HandJointSample, HandSkeletonState,
    MotionPoseState, PoseFrameData, Posef, Quatf, Vec3f,
};
use pico_ipc::time::MonotonicNs;

use openxr_pico::input::PROFILE_EXT_EYE_GAZE;
use openxr_pico::tracking::{
    IDENTITY_QUAT, POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY, POSE_FLAGS_TRACKED,
};

use crate::harness::*;

// =============================================================================
// 4. 26 关节手势追踪与眼动追踪全函数链路
// =============================================================================

#[test]
fn hand_tracking_26_joints_and_eye_gaze_full_pipeline() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("ext-features", 1);
    let inst = server
        .create_instance_with_exts(
            gipa,
            &[
                c"XR_MND_headless",
                c"XR_EXT_hand_tracking",
                c"XR_EXT_eye_gaze_interaction",
            ],
        )
        .expect("创建扩展实例失败");
    let (sys_id, sess) = create_headless_session(gipa, inst);

    // 1) 系统属性链同时上报手势追踪与眼动追踪支持
    let get_sys_props: pfn::GetSystemProperties =
        unsafe { load_fn(gipa, inst, c"xrGetSystemProperties") };
    let mut eye_sys = SystemEyeGazeInteractionPropertiesEXT {
        ty: SystemEyeGazeInteractionPropertiesEXT::TYPE,
        next: ptr::null_mut(),
        supports_eye_gaze_interaction: openxr_sys::Bool32::from_raw(0),
    };
    let mut hand_sys = SystemHandTrackingPropertiesEXT {
        ty: SystemHandTrackingPropertiesEXT::TYPE,
        next: (&raw mut eye_sys).cast::<c_void>(),
        supports_hand_tracking: openxr_sys::Bool32::from_raw(0),
    };
    let mut sys_props = SystemProperties {
        ty: SystemProperties::TYPE,
        next: (&raw mut hand_sys).cast::<c_void>(),
        system_id: SystemId::NULL,
        vendor_id: 0,
        system_name: [0; 256],
        graphics_properties: openxr_sys::SystemGraphicsProperties {
            max_swapchain_image_height: 0,
            max_swapchain_image_width: 0,
            max_layer_count: 0,
        },
        tracking_properties: openxr_sys::SystemTrackingProperties {
            orientation_tracking: openxr_sys::Bool32::from_raw(0),
            position_tracking: openxr_sys::Bool32::from_raw(0),
        },
    };
    assert_eq!(
        unsafe { get_sys_props(inst, sys_id, &raw mut sys_props) },
        XrResult::SUCCESS
    );
    assert_eq!(hand_sys.supports_hand_tracking.into_raw(), 1);
    assert_eq!(eye_sys.supports_eye_gaze_interaction.into_raw(), 1);

    let create_ref_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let locate_space: pfn::LocateSpace = unsafe { load_fn(gipa, inst, c"xrLocateSpace") };
    let mut stage = Space::NULL;
    let stage_ci = ReferenceSpaceCreateInfo {
        ty: ReferenceSpaceCreateInfo::TYPE,
        next: ptr::null(),
        reference_space_type: ReferenceSpaceType::STAGE,
        pose_in_reference_space: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { create_ref_space(sess, &raw const stage_ci, &raw mut stage) },
        XrResult::SUCCESS
    );

    // 2) 26 关节手势追踪（发布连续两帧验证位置、半径与线速度/角速度差分计算）
    let create_hand: pfn::CreateHandTrackerEXT =
        unsafe { load_fn(gipa, inst, c"xrCreateHandTrackerEXT") };
    let locate_hand: pfn::LocateHandJointsEXT =
        unsafe { load_fn(gipa, inst, c"xrLocateHandJointsEXT") };
    let destroy_hand: pfn::DestroyHandTrackerEXT =
        unsafe { load_fn(gipa, inst, c"xrDestroyHandTrackerEXT") };

    let mut left_tracker = HandTrackerEXT::NULL;
    let ht_ci = HandTrackerCreateInfoEXT {
        ty: HandTrackerCreateInfoEXT::TYPE,
        next: ptr::null(),
        hand: HandEXT::LEFT,
        hand_joint_set: HandJointSetEXT::DEFAULT,
    };
    assert_eq!(
        unsafe { create_hand(sess, &raw const ht_ci, &raw mut left_tracker) },
        XrResult::SUCCESS
    );

    let t0 = MonotonicNs::from_raw_ns(80_000_000_000);
    let t1 = t0.saturating_add_ns(20_000_000); // +20ms
    let make_hand_joints = |x_shift: f32,
                            yaw_rad: f32,
                            lin_vel: Vec3f,
                            ang_vel: Vec3f,
                            vel_flags: u32|
     -> HandSkeletonState {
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
                        x: x_shift + (i as f32) * 0.01,
                        y: 1.2,
                        z: -0.4,
                    },
                },
                radius: 0.008 + (i as f32) * 0.0005,
                flags: POSE_FLAGS_TRACKED,
                velocity_flags: vel_flags,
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
            left_hand: make_hand_joints(0.0, 0.0, Vec3f::default(), Vec3f::default(), 0),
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
    let loc_info0 = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: stage,
        time: Time::from_nanos(t0.as_ns()),
    };
    assert_eq!(
        unsafe { locate_hand(left_tracker, &raw const loc_info0, &raw mut locs_struct) },
        XrResult::SUCCESS
    );
    assert_eq!(locs_struct.is_active.into_raw(), 1);
    assert!((joint_locs[25].pose.position.x - 0.25).abs() < 1e-5);
    assert!((joint_locs[25].radius - (0.008 + 25.0 * 0.0005)).abs() < 1e-5);

    // 第 2 帧：X 位移 +0.04m（20ms -> 2.0 m/s），绕 Y 旋转 +0.06 rad（20ms -> 3.0 rad/s）
    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: t1,
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: IDENTITY_QUAT,
                    position: Vec3f {
                        x: 0.2,
                        y: 1.7,
                        z: -0.1,
                    },
                },
                linear_velocity: Vec3f {
                    x: 1.0,
                    y: 0.0,
                    z: 0.0,
                },
                angular_velocity: Vec3f::default(),
                flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
            },
            left_controller: ControllerInputState {
                motion: MotionPoseState {
                    pose: Posef {
                        orientation: IDENTITY_QUAT,
                        position: Vec3f {
                            x: -0.3,
                            y: 1.0,
                            z: -0.4,
                        },
                    },
                    linear_velocity: Vec3f::default(),
                    angular_velocity: Vec3f::default(),
                    flags: POSE_FLAGS_TRACKED,
                },
                active: 1,
                ..ControllerInputState::default()
            },
            left_hand: make_hand_joints(
                0.04,
                0.06,
                Vec3f {
                    x: 2.0,
                    y: 0.0,
                    z: 0.0,
                },
                Vec3f {
                    x: 0.0,
                    y: 3.0,
                    z: 0.0,
                },
                0x03,
            ),
            eye_gaze: EyeGazeState {
                pose: Posef {
                    orientation: IDENTITY_QUAT,
                    position: Vec3f {
                        x: 0.2,
                        y: 1.7,
                        z: -0.15,
                    },
                },
                active: 1,
                _pad: [0; 3],
            },
            ..PoseFrameData::default()
        },
    );
    let loc_info1 = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: stage,
        time: Time::from_nanos(t1.as_ns()),
    };
    assert_eq!(
        unsafe { locate_hand(left_tracker, &raw const loc_info1, &raw mut locs_struct) },
        XrResult::SUCCESS
    );
    assert!(
        joint_vels[0]
            .velocity_flags
            .contains(SpaceVelocityFlags::LINEAR_VALID | SpaceVelocityFlags::ANGULAR_VALID)
    );
    assert!((joint_vels[0].linear_velocity.x - 2.0).abs() < 1e-3);
    assert!((joint_vels[0].angular_velocity.y - 3.0).abs() < 1e-3);
    assert_eq!(unsafe { destroy_hand(left_tracker) }, XrResult::SUCCESS);

    // 3) 眼动追踪：绑定 /user/eyes_ext/input/gaze_ext/pose 并核验 EyeGazeSampleTimeEXT
    let str_to_path: pfn::StringToPath = unsafe { load_fn(gipa, inst, c"xrStringToPath") };
    let create_set: pfn::CreateActionSet = unsafe { load_fn(gipa, inst, c"xrCreateActionSet") };
    let create_action: pfn::CreateAction = unsafe { load_fn(gipa, inst, c"xrCreateAction") };
    let suggest: pfn::SuggestInteractionProfileBindings =
        unsafe { load_fn(gipa, inst, c"xrSuggestInteractionProfileBindings") };
    let attach: pfn::AttachSessionActionSets =
        unsafe { load_fn(gipa, inst, c"xrAttachSessionActionSets") };
    let create_act_space: pfn::CreateActionSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateActionSpace") };

    let to_path = |s: &str| -> XrPath {
        let c = CString::new(s).unwrap();
        let mut p = XrPath::NULL;
        assert_eq!(
            unsafe { str_to_path(inst, c.as_ptr(), &raw mut p) },
            XrResult::SUCCESS
        );
        p
    };

    let mut eye_set = ActionSet::NULL;
    let set_ci = ActionSetCreateInfo {
        ty: ActionSetCreateInfo::TYPE,
        next: ptr::null(),
        action_set_name: copy_name("eye_set"),
        localized_action_set_name: copy_name("Eye Set"),
        priority: 0,
    };
    assert_eq!(
        unsafe { create_set(inst, &raw const set_ci, &raw mut eye_set) },
        XrResult::SUCCESS
    );

    let mut gaze_action = Action::NULL;
    let act_ci = ActionCreateInfo {
        ty: ActionCreateInfo::TYPE,
        next: ptr::null(),
        action_name: copy_name("gaze_pose"),
        action_type: ActionType::POSE_INPUT,
        count_subaction_paths: 0,
        subaction_paths: ptr::null(),
        localized_action_name: copy_name("Gaze Pose"),
    };
    assert_eq!(
        unsafe { create_action(eye_set, &raw const act_ci, &raw mut gaze_action) },
        XrResult::SUCCESS
    );

    let gaze_binding = ActionSuggestedBinding {
        action: gaze_action,
        binding: to_path("/user/eyes_ext/input/gaze_ext/pose"),
    };
    let eye_suggest = InteractionProfileSuggestedBinding {
        ty: InteractionProfileSuggestedBinding::TYPE,
        next: ptr::null(),
        interaction_profile: to_path(PROFILE_EXT_EYE_GAZE),
        count_suggested_bindings: 1,
        suggested_bindings: &raw const gaze_binding,
    };
    assert_eq!(
        unsafe { suggest(inst, &raw const eye_suggest) },
        XrResult::SUCCESS
    );
    let attach_info = SessionActionSetsAttachInfo {
        ty: SessionActionSetsAttachInfo::TYPE,
        next: ptr::null(),
        count_action_sets: 1,
        action_sets: &raw const eye_set,
    };
    assert_eq!(
        unsafe { attach(sess, &raw const attach_info) },
        XrResult::SUCCESS
    );

    let mut gaze_space = Space::NULL;
    let gaze_sp_ci = ActionSpaceCreateInfo {
        ty: ActionSpaceCreateInfo::TYPE,
        next: ptr::null(),
        action: gaze_action,
        subaction_path: XrPath::NULL,
        pose_in_action_space: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { create_act_space(sess, &raw const gaze_sp_ci, &raw mut gaze_space) },
        XrResult::SUCCESS
    );

    let mut gaze_sample = EyeGazeSampleTimeEXT {
        ty: EyeGazeSampleTimeEXT::TYPE,
        next: ptr::null_mut(),
        time: Time::from_nanos(0),
    };
    let mut gaze_loc = SpaceLocation {
        ty: SpaceLocation::TYPE,
        next: (&raw mut gaze_sample).cast::<c_void>(),
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
    };
    assert_eq!(
        unsafe {
            locate_space(
                gaze_space,
                stage,
                Time::from_nanos(t1.as_ns()),
                &raw mut gaze_loc,
            )
        },
        XrResult::SUCCESS
    );
    assert!(
        gaze_loc.location_flags.contains(
            SpaceLocationFlags::ORIENTATION_TRACKED | SpaceLocationFlags::POSITION_TRACKED
        )
    );
    assert!((gaze_loc.pose.position.z - (-0.15)).abs() < 1e-5);
    assert_eq!(gaze_sample.time.as_nanos(), t1.as_ns());

    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}
