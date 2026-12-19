use std::ffi::CStr;
use std::ptr;

use openxr_sys::{
    Action, ActionCreateInfo, ActionSet, ActionSetCreateInfo, ActionSpaceCreateInfo,
    ActionStateBoolean, ActionStateFloat, ActionStateGetInfo, ActionStatePose, ActionStateVector2f,
    ActionSuggestedBinding, ActionType, ActionsSyncInfo, ActiveActionSet, Bool32,
    EyeGazeSampleTimeEXT, HandEXT, HandJointLocationEXT, HandJointLocationsEXT,
    HandJointsLocateInfoEXT, HandTrackerCreateInfoEXT, HandTrackerEXT, Handle, Instance,
    InteractionProfileSuggestedBinding, Path as XrPath, Result as XrResult, Session,
    SessionActionSetsAttachInfo, Space, SpaceLocation, SpaceLocationFlags, Time,
};
use pico_ipc::shm::HAND_JOINT_COUNT;
use pico_ipc::time::MonotonicNs;

use crate::openxr_cdylib_e2e::{OpenXrFns, fixed_cstr, identity_xr_pose};

pub(crate) fn verify_hand_eye_and_controller_profiles(
    xr: &OpenXrFns,
    inst: Instance,
    sess: Session,
    local_space: Space,
    sample_time: MonotonicNs,
) {
    let &OpenXrFns {
        xr_attach_sets,
        xr_create_action,
        xr_create_action_set,
        xr_create_action_space,
        xr_create_hand_tracker,
        xr_destroy_hand_tracker,
        xr_destroy_space,
        xr_get_bool,
        xr_get_float,
        xr_get_pose,
        xr_get_vec2,
        xr_locate_hand_joints,
        xr_locate_space,
        xr_string_to_path,
        xr_suggest_bindings,
        xr_sync_actions,
        ..
    } = xr;
    // 1) XR_EXT_hand_tracking 26 关节手势追踪
    let mut hand_tracker = HandTrackerEXT::NULL;
    let ht_ci = HandTrackerCreateInfoEXT {
        ty: HandTrackerCreateInfoEXT::TYPE,
        next: ptr::null(),
        hand: HandEXT::LEFT,
        hand_joint_set: openxr_sys::HandJointSetEXT::DEFAULT,
    };
    assert_eq!(
        unsafe { xr_create_hand_tracker(sess, &raw const ht_ci, &raw mut hand_tracker) },
        XrResult::SUCCESS
    );
    let mut joint_locs = [HandJointLocationEXT {
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
        radius: 0.0,
    }; HAND_JOINT_COUNT];
    let locate_info = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: local_space,
        time: Time::from_nanos(sample_time.as_ns()),
    };
    let mut locs = HandJointLocationsEXT {
        ty: HandJointLocationsEXT::TYPE,
        next: ptr::null_mut(),
        is_active: Bool32::from_raw(0),
        joint_count: HAND_JOINT_COUNT as u32,
        joint_locations: joint_locs.as_mut_ptr(),
    };
    assert_eq!(
        unsafe { xr_locate_hand_joints(hand_tracker, &raw const locate_info, &raw mut locs) },
        XrResult::SUCCESS
    );
    assert_eq!(locs.is_active.into_raw(), 1);
    assert!(joint_locs.iter().all(|j| {
        j.location_flags
            .contains(SpaceLocationFlags::POSITION_TRACKED)
            && (j.radius - 0.012).abs() < 1e-5
    }));
    assert_eq!(
        unsafe { xr_destroy_hand_tracker(hand_tracker) },
        XrResult::SUCCESS
    );

    // 3) 6 套主流手柄 Profile + 眼动追踪 ActionSet
    let to_path = |s: &CStr| -> XrPath {
        let mut p = XrPath::NULL;
        assert_eq!(
            unsafe { xr_string_to_path(inst, s.as_ptr(), &raw mut p) },
            XrResult::SUCCESS
        );
        p
    };

    let mut action_set = ActionSet::NULL;
    let as_ci = ActionSetCreateInfo {
        ty: ActionSetCreateInfo::TYPE,
        next: ptr::null(),
        action_set_name: fixed_cstr::<64>("joint_actions"),
        localized_action_set_name: fixed_cstr::<128>("Joint Actions"),
        priority: 0,
    };
    assert_eq!(
        unsafe { xr_create_action_set(inst, &raw const as_ci, &raw mut action_set) },
        XrResult::SUCCESS
    );

    let mk_action = |name: &str, ty: ActionType| -> Action {
        let mut a = Action::NULL;
        let ci = ActionCreateInfo {
            ty: ActionCreateInfo::TYPE,
            next: ptr::null(),
            action_name: fixed_cstr::<64>(name),
            action_type: ty,
            count_subaction_paths: 0,
            subaction_paths: ptr::null(),
            localized_action_name: fixed_cstr::<128>(name),
        };
        assert_eq!(
            unsafe { xr_create_action(action_set, &raw const ci, &raw mut a) },
            XrResult::SUCCESS
        );
        a
    };

    let act_trigger = mk_action("trigger_val", ActionType::FLOAT_INPUT);
    let act_btn = mk_action("btn_click", ActionType::BOOLEAN_INPUT);
    let act_stick = mk_action("stick_vec2", ActionType::VECTOR2F_INPUT);
    let act_grip = mk_action("grip_pose", ActionType::POSE_INPUT);
    let act_eye = mk_action("eye_gaze", ActionType::POSE_INPUT);

    // 对全部 6 套主流手柄 Profile 提交绑定建议
    let six_profiles: [(&CStr, &CStr, &CStr, &CStr); 6] = [
        (
            c"/interaction_profiles/bytedance/pico4_controller",
            c"/user/hand/left/input/trigger/value",
            c"/user/hand/left/input/x/click",
            c"/user/hand/left/input/thumbstick",
        ),
        (
            c"/interaction_profiles/oculus/touch_controller",
            c"/user/hand/left/input/trigger/value",
            c"/user/hand/left/input/x/click",
            c"/user/hand/left/input/thumbstick",
        ),
        (
            c"/interaction_profiles/valve/index_controller",
            c"/user/hand/left/input/trigger/value",
            c"/user/hand/left/input/a/click",
            c"/user/hand/left/input/thumbstick",
        ),
        (
            c"/interaction_profiles/microsoft/motion_controller",
            c"/user/hand/left/input/trigger/value",
            c"/user/hand/left/input/menu/click",
            c"/user/hand/left/input/thumbstick",
        ),
        (
            c"/interaction_profiles/htc/vive_controller",
            c"/user/hand/left/input/trigger/value",
            c"/user/hand/left/input/menu/click",
            c"/user/hand/left/input/trackpad",
        ),
        (
            c"/interaction_profiles/khr/simple_controller",
            c"/user/hand/left/input/select/click",
            c"/user/hand/left/input/select/click",
            c"/user/hand/left/input/grip/pose",
        ),
    ];

    for (prof_c, trig_c, btn_c, stick_c) in six_profiles {
        let mut bindings = vec![
            ActionSuggestedBinding {
                action: act_trigger,
                binding: to_path(trig_c),
            },
            ActionSuggestedBinding {
                action: act_btn,
                binding: to_path(btn_c),
            },
            ActionSuggestedBinding {
                action: act_grip,
                binding: to_path(c"/user/hand/left/input/grip/pose"),
            },
        ];
        if prof_c != c"/interaction_profiles/khr/simple_controller" {
            bindings.push(ActionSuggestedBinding {
                action: act_stick,
                binding: to_path(stick_c),
            });
        }
        let suggest = InteractionProfileSuggestedBinding {
            ty: InteractionProfileSuggestedBinding::TYPE,
            next: ptr::null(),
            interaction_profile: to_path(prof_c),
            count_suggested_bindings: bindings.len() as u32,
            suggested_bindings: bindings.as_ptr(),
        };
        assert_eq!(
            unsafe { xr_suggest_bindings(inst, &raw const suggest) },
            XrResult::SUCCESS,
            "Profile {prof_c:?} 绑定建议失败"
        );
    }

    // 眼动追踪 Profile
    let eye_binding = [ActionSuggestedBinding {
        action: act_eye,
        binding: to_path(c"/user/eyes_ext/input/gaze_ext/pose"),
    }];
    let eye_suggest = InteractionProfileSuggestedBinding {
        ty: InteractionProfileSuggestedBinding::TYPE,
        next: ptr::null(),
        interaction_profile: to_path(c"/interaction_profiles/ext/eye_gaze_interaction"),
        count_suggested_bindings: 1,
        suggested_bindings: eye_binding.as_ptr(),
    };
    assert_eq!(
        unsafe { xr_suggest_bindings(inst, &raw const eye_suggest) },
        XrResult::SUCCESS
    );

    let attach = SessionActionSetsAttachInfo {
        ty: SessionActionSetsAttachInfo::TYPE,
        next: ptr::null(),
        count_action_sets: 1,
        action_sets: &raw const action_set,
    };
    assert_eq!(
        unsafe { xr_attach_sets(sess, &raw const attach) },
        XrResult::SUCCESS
    );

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
        unsafe { xr_sync_actions(sess, &raw const sync_info) },
        XrResult::SUCCESS
    );

    let mut bool_st = ActionStateBoolean {
        ty: ActionStateBoolean::TYPE,
        next: ptr::null_mut(),
        current_state: Bool32::from_raw(0),
        changed_since_last_sync: Bool32::from_raw(0),
        last_change_time: Time::from_nanos(0),
        is_active: Bool32::from_raw(0),
    };
    let get_bool = ActionStateGetInfo {
        ty: ActionStateGetInfo::TYPE,
        next: ptr::null(),
        action: act_btn,
        subaction_path: XrPath::NULL,
    };
    assert_eq!(
        unsafe { xr_get_bool(sess, &raw const get_bool, &raw mut bool_st) },
        XrResult::SUCCESS
    );
    assert_eq!(bool_st.is_active.into_raw(), 1);
    assert_eq!(bool_st.current_state.into_raw(), 1);

    let mut flt_st = ActionStateFloat {
        ty: ActionStateFloat::TYPE,
        next: ptr::null_mut(),
        current_state: 0.0,
        changed_since_last_sync: Bool32::from_raw(0),
        last_change_time: Time::from_nanos(0),
        is_active: Bool32::from_raw(0),
    };
    let get_flt = ActionStateGetInfo {
        ty: ActionStateGetInfo::TYPE,
        next: ptr::null(),
        action: act_trigger,
        subaction_path: XrPath::NULL,
    };
    assert_eq!(
        unsafe { xr_get_float(sess, &raw const get_flt, &raw mut flt_st) },
        XrResult::SUCCESS
    );
    assert!((flt_st.current_state - 0.85).abs() < 1e-4);

    let mut v2_st = ActionStateVector2f {
        ty: ActionStateVector2f::TYPE,
        next: ptr::null_mut(),
        current_state: openxr_sys::Vector2f { x: 0.0, y: 0.0 },
        changed_since_last_sync: Bool32::from_raw(0),
        last_change_time: Time::from_nanos(0),
        is_active: Bool32::from_raw(0),
    };
    let get_v2 = ActionStateGetInfo {
        ty: ActionStateGetInfo::TYPE,
        next: ptr::null(),
        action: act_stick,
        subaction_path: XrPath::NULL,
    };
    assert_eq!(
        unsafe { xr_get_vec2(sess, &raw const get_v2, &raw mut v2_st) },
        XrResult::SUCCESS
    );
    assert!((v2_st.current_state.x - 0.6).abs() < 1e-4);
    assert!((v2_st.current_state.y - (-0.4)).abs() < 1e-4);

    let mut pose_st = ActionStatePose {
        ty: ActionStatePose::TYPE,
        next: ptr::null_mut(),
        is_active: Bool32::from_raw(0),
    };
    let get_pose = ActionStateGetInfo {
        ty: ActionStateGetInfo::TYPE,
        next: ptr::null(),
        action: act_grip,
        subaction_path: XrPath::NULL,
    };
    assert_eq!(
        unsafe { xr_get_pose(sess, &raw const get_pose, &raw mut pose_st) },
        XrResult::SUCCESS
    );
    assert_eq!(pose_st.is_active.into_raw(), 1);

    // 验证眼动追踪空间定位与 EyeGazeSampleTimeEXT
    let mut eye_space = Space::NULL;
    let eye_sp_ci = ActionSpaceCreateInfo {
        ty: ActionSpaceCreateInfo::TYPE,
        next: ptr::null(),
        action: act_eye,
        subaction_path: XrPath::NULL,
        pose_in_action_space: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { xr_create_action_space(sess, &raw const eye_sp_ci, &raw mut eye_space) },
        XrResult::SUCCESS
    );
    let mut eye_time = EyeGazeSampleTimeEXT {
        ty: EyeGazeSampleTimeEXT::TYPE,
        next: ptr::null_mut(),
        time: Time::from_nanos(0),
    };
    let mut eye_loc = SpaceLocation {
        ty: SpaceLocation::TYPE,
        next: (&raw mut eye_time).cast(),
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
    };
    assert_eq!(
        unsafe {
            xr_locate_space(
                eye_space,
                local_space,
                Time::from_nanos(sample_time.as_ns()),
                &raw mut eye_loc,
            )
        },
        XrResult::SUCCESS
    );
    assert!(
        eye_loc
            .location_flags
            .contains(SpaceLocationFlags::POSITION_TRACKED)
    );
    assert_eq!(eye_time.time.as_nanos(), sample_time.as_ns());
    assert_eq!(unsafe { xr_destroy_space(eye_space) }, XrResult::SUCCESS);
}
