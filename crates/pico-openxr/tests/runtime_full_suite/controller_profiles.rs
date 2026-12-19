use std::ffi::CString;
use std::ptr;

use openxr_sys::{
    Action, ActionCreateInfo, ActionSet, ActionSetCreateInfo, ActionSpaceCreateInfo,
    ActionStateBoolean, ActionStateFloat, ActionStateGetInfo, ActionStatePose, ActionStateVector2f,
    ActionSuggestedBinding, ActionType, ActionsSyncInfo, ActiveActionSet, Duration,
    EventDataBuffer, EventDataInteractionProfileChanged, EventDataSessionStateChanged, Handle,
    HapticActionInfo, HapticBaseHeader, HapticVibration, InteractionProfileState,
    InteractionProfileSuggestedBinding, Path as XrPath, ReferenceSpaceCreateInfo,
    ReferenceSpaceType, Result as XrResult, SessionActionSetsAttachInfo, SessionState, Space,
    SpaceLocation, SpaceLocationFlags, Time, pfn,
};
use pico_ipc::shm::{ControllerInputState, MotionPoseState, PoseFrameData, Posef, Vec2f, Vec3f};
use pico_ipc::time::MonotonicNs;

use openxr_pico::input::{
    PROFILE_HTC_VIVE, PROFILE_KHR_SIMPLE, PROFILE_MICROSOFT_MOTION, PROFILE_OCULUS_TOUCH,
    PROFILE_PICO_NEO3, PROFILE_PICO4, PROFILE_VALVE_INDEX, controller_buttons,
};
use openxr_pico::tracking::{IDENTITY_QUAT, POSE_FLAGS_TRACKED};

use crate::harness::*;

// =============================================================================
// 3. 全部 6 套主流手柄 Profile + PICO Neo 3 映射、位姿与触觉测试
// =============================================================================

struct ProfileTestSpec {
    profile_path: &'static str,
    bool_path: &'static str,
    float_path: &'static str,
    vec2_path: Option<&'static str>,
    grip_path: &'static str,
    aim_path: &'static str,
    haptic_path: &'static str,
    expected_button_bit: u64,
}

#[test]
fn all_six_mainstream_controller_profiles_buttons_axes_poses_and_haptics() {
    let profiles = [
        ProfileTestSpec {
            profile_path: PROFILE_KHR_SIMPLE,
            bool_path: "/user/hand/right/input/select/click",
            float_path: "/user/hand/right/input/menu/click",
            vec2_path: None,
            grip_path: "/user/hand/right/input/grip/pose",
            aim_path: "/user/hand/right/input/aim/pose",
            haptic_path: "/user/hand/right/output/haptic",
            expected_button_bit: controller_buttons::TRIGGER,
        },
        ProfileTestSpec {
            profile_path: PROFILE_PICO4,
            bool_path: "/user/hand/right/input/a/click",
            float_path: "/user/hand/right/input/trigger/value",
            vec2_path: Some("/user/hand/right/input/thumbstick"),
            grip_path: "/user/hand/right/input/grip/pose",
            aim_path: "/user/hand/right/input/aim/pose",
            haptic_path: "/user/hand/right/output/haptic",
            expected_button_bit: controller_buttons::A_OR_X,
        },
        ProfileTestSpec {
            profile_path: PROFILE_PICO_NEO3,
            bool_path: "/user/hand/left/input/x/click",
            float_path: "/user/hand/left/input/squeeze/value",
            vec2_path: Some("/user/hand/left/input/thumbstick"),
            grip_path: "/user/hand/left/input/grip/pose",
            aim_path: "/user/hand/left/input/aim/pose",
            haptic_path: "/user/hand/left/output/haptic",
            expected_button_bit: controller_buttons::A_OR_X,
        },
        ProfileTestSpec {
            profile_path: PROFILE_OCULUS_TOUCH,
            bool_path: "/user/hand/right/input/b/click",
            float_path: "/user/hand/right/input/trigger/value",
            vec2_path: Some("/user/hand/right/input/thumbstick"),
            grip_path: "/user/hand/right/input/grip/pose",
            aim_path: "/user/hand/right/input/aim/pose",
            haptic_path: "/user/hand/right/output/haptic",
            expected_button_bit: controller_buttons::B_OR_Y,
        },
        ProfileTestSpec {
            profile_path: PROFILE_VALVE_INDEX,
            bool_path: "/user/hand/left/input/a/click",
            float_path: "/user/hand/left/input/squeeze/force",
            vec2_path: Some("/user/hand/left/input/thumbstick"),
            grip_path: "/user/hand/left/input/grip/pose",
            aim_path: "/user/hand/left/input/aim/pose",
            haptic_path: "/user/hand/left/output/haptic",
            expected_button_bit: controller_buttons::A_OR_X,
        },
        ProfileTestSpec {
            profile_path: PROFILE_HTC_VIVE,
            bool_path: "/user/hand/right/input/trackpad/click",
            float_path: "/user/hand/right/input/trigger/value",
            vec2_path: Some("/user/hand/right/input/trackpad"),
            grip_path: "/user/hand/right/input/grip/pose",
            aim_path: "/user/hand/right/input/aim/pose",
            haptic_path: "/user/hand/right/output/haptic",
            expected_button_bit: controller_buttons::TRACKPAD,
        },
        ProfileTestSpec {
            profile_path: PROFILE_MICROSOFT_MOTION,
            bool_path: "/user/hand/left/input/thumbstick/click",
            float_path: "/user/hand/left/input/trigger/value",
            vec2_path: Some("/user/hand/left/input/thumbstick"),
            grip_path: "/user/hand/left/input/grip/pose",
            aim_path: "/user/hand/left/input/aim/pose",
            haptic_path: "/user/hand/left/output/haptic",
            expected_button_bit: controller_buttons::THUMBSTICK,
        },
    ];

    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("profiles", profiles.len());

    let sample_t = MonotonicNs::from_raw_ns(77_000_000_000);
    let ctrl_state = |btn_mask: u64, x_pos: f32| ControllerInputState {
        motion: MotionPoseState {
            pose: Posef {
                orientation: IDENTITY_QUAT,
                position: Vec3f {
                    x: x_pos,
                    y: 1.1,
                    z: -0.35,
                },
            },
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
            flags: POSE_FLAGS_TRACKED,
        },
        buttons_pressed: btn_mask | controller_buttons::MENU,
        buttons_touched: btn_mask,
        thumbstick: Vec2f { x: 0.65, y: -0.45 },
        trigger_value: 0.85,
        grip_value: 0.72,
        active: 1,
        _pad: [0; 7],
    };

    for spec in &profiles {
        let is_left = spec.bool_path.starts_with("/user/hand/left");
        let hand_user_path = if is_left {
            "/user/hand/left"
        } else {
            "/user/hand/right"
        };

        server.shm_writer.publish_pose(
            1,
            &PoseFrameData {
                sample_time: sample_t,
                left_controller: ctrl_state(spec.expected_button_bit, -0.25),
                right_controller: ctrl_state(spec.expected_button_bit, 0.25),
                ..PoseFrameData::default()
            },
        );

        let inst = server
            .create_instance_with_exts(gipa, &[c"XR_MND_headless", c"XR_BD_controller_interaction"])
            .expect("创建实例失败");
        let (_sys, sess) = create_headless_session(gipa, inst);

        let str_to_path: pfn::StringToPath = unsafe { load_fn(gipa, inst, c"xrStringToPath") };
        let create_set: pfn::CreateActionSet = unsafe { load_fn(gipa, inst, c"xrCreateActionSet") };
        let create_action: pfn::CreateAction = unsafe { load_fn(gipa, inst, c"xrCreateAction") };
        let suggest: pfn::SuggestInteractionProfileBindings =
            unsafe { load_fn(gipa, inst, c"xrSuggestInteractionProfileBindings") };
        let attach: pfn::AttachSessionActionSets =
            unsafe { load_fn(gipa, inst, c"xrAttachSessionActionSets") };
        let get_profile: pfn::GetCurrentInteractionProfile =
            unsafe { load_fn(gipa, inst, c"xrGetCurrentInteractionProfile") };
        let poll_event: pfn::PollEvent = unsafe { load_fn(gipa, inst, c"xrPollEvent") };
        let sync: pfn::SyncActions = unsafe { load_fn(gipa, inst, c"xrSyncActions") };
        let get_bool: pfn::GetActionStateBoolean =
            unsafe { load_fn(gipa, inst, c"xrGetActionStateBoolean") };
        let get_float: pfn::GetActionStateFloat =
            unsafe { load_fn(gipa, inst, c"xrGetActionStateFloat") };
        let get_vec2: pfn::GetActionStateVector2f =
            unsafe { load_fn(gipa, inst, c"xrGetActionStateVector2f") };
        let get_pose: pfn::GetActionStatePose =
            unsafe { load_fn(gipa, inst, c"xrGetActionStatePose") };
        let create_ref_space: pfn::CreateReferenceSpace =
            unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
        let create_act_space: pfn::CreateActionSpace =
            unsafe { load_fn(gipa, inst, c"xrCreateActionSpace") };
        let locate_space: pfn::LocateSpace = unsafe { load_fn(gipa, inst, c"xrLocateSpace") };
        let apply_haptic: pfn::ApplyHapticFeedback =
            unsafe { load_fn(gipa, inst, c"xrApplyHapticFeedback") };
        let stop_haptic: pfn::StopHapticFeedback =
            unsafe { load_fn(gipa, inst, c"xrStopHapticFeedback") };

        let to_path = |s: &str| -> XrPath {
            let c = CString::new(s).unwrap();
            let mut p = XrPath::NULL;
            assert_eq!(
                unsafe { str_to_path(inst, c.as_ptr(), &raw mut p) },
                XrResult::SUCCESS,
                "xrStringToPath({s}) 失败"
            );
            p
        };

        let mut action_set = ActionSet::NULL;
        let set_ci = ActionSetCreateInfo {
            ty: ActionSetCreateInfo::TYPE,
            next: ptr::null(),
            action_set_name: copy_name("gameplay"),
            localized_action_set_name: copy_name("Gameplay"),
            priority: 0,
        };
        assert_eq!(
            unsafe { create_set(inst, &raw const set_ci, &raw mut action_set) },
            XrResult::SUCCESS
        );

        let mk_action = |name: &str, ty: ActionType| -> Action {
            let mut act = Action::NULL;
            let ci = ActionCreateInfo {
                ty: ActionCreateInfo::TYPE,
                next: ptr::null(),
                action_name: copy_name(name),
                action_type: ty,
                count_subaction_paths: 0,
                subaction_paths: ptr::null(),
                localized_action_name: copy_name(name),
            };
            assert_eq!(
                unsafe { create_action(action_set, &raw const ci, &raw mut act) },
                XrResult::SUCCESS
            );
            act
        };

        let act_bool = mk_action("btn", ActionType::BOOLEAN_INPUT);
        let act_float = mk_action("analog", ActionType::FLOAT_INPUT);
        let act_vec2 = mk_action("stick", ActionType::VECTOR2F_INPUT);
        let act_grip = mk_action("grip_pose", ActionType::POSE_INPUT);
        let act_aim = mk_action("aim_pose", ActionType::POSE_INPUT);
        let act_haptic = mk_action("vibe", ActionType::VIBRATION_OUTPUT);

        let mut bindings = vec![
            ActionSuggestedBinding {
                action: act_bool,
                binding: to_path(spec.bool_path),
            },
            ActionSuggestedBinding {
                action: act_float,
                binding: to_path(spec.float_path),
            },
            ActionSuggestedBinding {
                action: act_grip,
                binding: to_path(spec.grip_path),
            },
            ActionSuggestedBinding {
                action: act_aim,
                binding: to_path(spec.aim_path),
            },
            ActionSuggestedBinding {
                action: act_haptic,
                binding: to_path(spec.haptic_path),
            },
        ];
        if let Some(v2p) = spec.vec2_path {
            bindings.push(ActionSuggestedBinding {
                action: act_vec2,
                binding: to_path(v2p),
            });
        }

        let profile_path = to_path(spec.profile_path);
        let suggest_info = InteractionProfileSuggestedBinding {
            ty: InteractionProfileSuggestedBinding::TYPE,
            next: ptr::null(),
            interaction_profile: profile_path,
            count_suggested_bindings: bindings.len() as u32,
            suggested_bindings: bindings.as_ptr(),
        };
        assert_eq!(
            unsafe { suggest(inst, &raw const suggest_info) },
            XrResult::SUCCESS,
            "Profile {} 建议绑定失败",
            spec.profile_path
        );

        let attach_info = SessionActionSetsAttachInfo {
            ty: SessionActionSetsAttachInfo::TYPE,
            next: ptr::null(),
            count_action_sets: 1,
            action_sets: &raw const action_set,
        };
        assert_eq!(
            unsafe { attach(sess, &raw const attach_info) },
            XrResult::SUCCESS
        );

        // 验证事件队列收到 SessionStateChanged 与 InteractionProfileChanged
        let mut saw_profile_event = false;
        let mut saw_focused_event = false;
        loop {
            let mut ev = EventDataBuffer {
                ty: EventDataBuffer::TYPE,
                next: ptr::null(),
                varying: [0; 4000],
            };
            let poll_res = unsafe { poll_event(inst, &raw mut ev) };
            if poll_res == XrResult::EVENT_UNAVAILABLE {
                break;
            }
            assert_eq!(poll_res, XrResult::SUCCESS);
            if ev.ty == EventDataInteractionProfileChanged::TYPE {
                saw_profile_event = true;
            } else if ev.ty == EventDataSessionStateChanged::TYPE {
                let st = unsafe { *(&raw const ev).cast::<EventDataSessionStateChanged>() };
                if st.state == SessionState::FOCUSED {
                    saw_focused_event = true;
                }
            }
        }
        assert!(saw_focused_event && saw_profile_event);

        // 验证 xrGetCurrentInteractionProfile 返回期望 Profile
        let mut cur_prof = InteractionProfileState {
            ty: InteractionProfileState::TYPE,
            next: ptr::null_mut(),
            interaction_profile: XrPath::NULL,
        };
        assert_eq!(
            unsafe { get_profile(sess, to_path(hand_user_path), &raw mut cur_prof) },
            XrResult::SUCCESS
        );
        assert_eq!(cur_prof.interaction_profile, profile_path);

        // 同步并读取 Bool / Float / Vec2 / Pose
        let active_set = ActiveActionSet {
            action_set,
            subaction_path: XrPath::NULL,
        };
        let sync_info = ActionsSyncInfo {
            ty: ActionsSyncInfo::TYPE,
            next: ptr::null(),
            count_active_action_sets: 1,
            active_action_sets: &raw const active_set,
        };
        assert_eq!(
            unsafe { sync(sess, &raw const sync_info) },
            XrResult::SUCCESS
        );

        let mut st_bool = ActionStateBoolean {
            ty: ActionStateBoolean::TYPE,
            next: ptr::null_mut(),
            current_state: openxr_sys::Bool32::from_raw(0),
            changed_since_last_sync: openxr_sys::Bool32::from_raw(0),
            last_change_time: Time::from_nanos(0),
            is_active: openxr_sys::Bool32::from_raw(0),
        };
        let gi_bool = ActionStateGetInfo {
            ty: ActionStateGetInfo::TYPE,
            next: ptr::null(),
            action: act_bool,
            subaction_path: XrPath::NULL,
        };
        assert_eq!(
            unsafe { get_bool(sess, &raw const gi_bool, &raw mut st_bool) },
            XrResult::SUCCESS
        );
        assert_eq!(st_bool.is_active.into_raw(), 1);
        assert_eq!(st_bool.current_state.into_raw(), 1);

        let mut st_float = ActionStateFloat {
            ty: ActionStateFloat::TYPE,
            next: ptr::null_mut(),
            current_state: 0.0,
            changed_since_last_sync: openxr_sys::Bool32::from_raw(0),
            last_change_time: Time::from_nanos(0),
            is_active: openxr_sys::Bool32::from_raw(0),
        };
        let gi_float = ActionStateGetInfo {
            ty: ActionStateGetInfo::TYPE,
            next: ptr::null(),
            action: act_float,
            subaction_path: XrPath::NULL,
        };
        assert_eq!(
            unsafe { get_float(sess, &raw const gi_float, &raw mut st_float) },
            XrResult::SUCCESS
        );
        assert_eq!(st_float.is_active.into_raw(), 1);
        assert!(st_float.current_state > 0.7);

        if spec.vec2_path.is_some() {
            let mut st_vec2 = ActionStateVector2f {
                ty: ActionStateVector2f::TYPE,
                next: ptr::null_mut(),
                current_state: openxr_sys::Vector2f { x: 0.0, y: 0.0 },
                changed_since_last_sync: openxr_sys::Bool32::from_raw(0),
                last_change_time: Time::from_nanos(0),
                is_active: openxr_sys::Bool32::from_raw(0),
            };
            let gi_vec2 = ActionStateGetInfo {
                ty: ActionStateGetInfo::TYPE,
                next: ptr::null(),
                action: act_vec2,
                subaction_path: XrPath::NULL,
            };
            assert_eq!(
                unsafe { get_vec2(sess, &raw const gi_vec2, &raw mut st_vec2) },
                XrResult::SUCCESS
            );
            assert_eq!(st_vec2.is_active.into_raw(), 1);
            assert!((st_vec2.current_state.x - 0.65).abs() < 1e-5);
            assert!((st_vec2.current_state.y - (-0.45)).abs() < 1e-5);
        }

        let mut st_pose = ActionStatePose {
            ty: ActionStatePose::TYPE,
            next: ptr::null_mut(),
            is_active: openxr_sys::Bool32::from_raw(0),
        };
        let gi_pose = ActionStateGetInfo {
            ty: ActionStateGetInfo::TYPE,
            next: ptr::null(),
            action: act_grip,
            subaction_path: XrPath::NULL,
        };
        assert_eq!(
            unsafe { get_pose(sess, &raw const gi_pose, &raw mut st_pose) },
            XrResult::SUCCESS
        );
        assert_eq!(st_pose.is_active.into_raw(), 1);

        // 验证 grip 与 aim 空间定位（aim 比 grip 向前偏移 -0.055m）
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

        let mut grip_space = Space::NULL;
        let grip_ci = ActionSpaceCreateInfo {
            ty: ActionSpaceCreateInfo::TYPE,
            next: ptr::null(),
            action: act_grip,
            subaction_path: XrPath::NULL,
            pose_in_action_space: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { create_act_space(sess, &raw const grip_ci, &raw mut grip_space) },
            XrResult::SUCCESS
        );

        let mut aim_space = Space::NULL;
        let aim_ci = ActionSpaceCreateInfo {
            ty: ActionSpaceCreateInfo::TYPE,
            next: ptr::null(),
            action: act_aim,
            subaction_path: XrPath::NULL,
            pose_in_action_space: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { create_act_space(sess, &raw const aim_ci, &raw mut aim_space) },
            XrResult::SUCCESS
        );

        let mut grip_loc = SpaceLocation {
            ty: SpaceLocation::TYPE,
            next: ptr::null_mut(),
            location_flags: SpaceLocationFlags::EMPTY,
            pose: identity_xr_pose(),
        };
        let mut aim_loc = grip_loc;
        assert_eq!(
            unsafe {
                locate_space(
                    grip_space,
                    stage,
                    Time::from_nanos(sample_t.as_ns()),
                    &raw mut grip_loc,
                )
            },
            XrResult::SUCCESS
        );
        assert_eq!(
            unsafe {
                locate_space(
                    aim_space,
                    stage,
                    Time::from_nanos(sample_t.as_ns()),
                    &raw mut aim_loc,
                )
            },
            XrResult::SUCCESS
        );
        assert!((aim_loc.pose.position.z - (grip_loc.pose.position.z - 0.055)).abs() < 1e-5);

        // 触觉震动施加与停止 C ABI 返回码规范校验
        let hap_info = HapticActionInfo {
            ty: HapticActionInfo::TYPE,
            next: ptr::null(),
            action: act_haptic,
            subaction_path: XrPath::NULL,
        };
        let vib = HapticVibration {
            ty: HapticVibration::TYPE,
            next: ptr::null(),
            duration: Duration::from_nanos(200_000_000),
            frequency: 160.0,
            amplitude: 0.75,
        };
        assert_eq!(
            unsafe {
                apply_haptic(
                    sess,
                    &raw const hap_info,
                    (&raw const vib).cast::<HapticBaseHeader>(),
                )
            },
            XrResult::SUCCESS
        );
        let invalid_vib = HapticVibration {
            amplitude: 1.5,
            ..vib
        };
        assert_eq!(
            unsafe {
                apply_haptic(
                    sess,
                    &raw const hap_info,
                    (&raw const invalid_vib).cast::<HapticBaseHeader>(),
                )
            },
            XrResult::ERROR_VALIDATION_FAILURE
        );
        let mismatch_hap_info = HapticActionInfo {
            action: act_bool,
            ..hap_info
        };
        assert_eq!(
            unsafe {
                apply_haptic(
                    sess,
                    &raw const mismatch_hap_info,
                    (&raw const vib).cast::<HapticBaseHeader>(),
                )
            },
            XrResult::ERROR_ACTION_TYPE_MISMATCH
        );

        assert_eq!(
            unsafe { stop_haptic(sess, &raw const hap_info) },
            XrResult::SUCCESS
        );
        assert_eq!(
            unsafe { stop_haptic(sess, &raw const mismatch_hap_info) },
            XrResult::ERROR_ACTION_TYPE_MISMATCH
        );

        let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
        let destroy_inst: pfn::DestroyInstance =
            unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };
        assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
        assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
    }
}
