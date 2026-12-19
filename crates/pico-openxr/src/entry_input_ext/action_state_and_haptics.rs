use std::ffi::c_char;

use openxr_sys::{
    ActionStateBoolean, ActionStateFloat, ActionStateGetInfo, ActionStatePose, ActionStateVector2f,
    ActionType, BoundSourcesForActionEnumerateInfo, Handle, HapticActionInfo, HapticBaseHeader,
    HapticVibration, InputSourceLocalizedNameFlags, InputSourceLocalizedNameGetInfo, Path,
    Result as XrResult, Session, SessionState,
};

use crate::abi::{
    ffi_guard, fill_two_call_c_str, fill_two_call_slice, mut_checked, ref_checked,
    validate_struct_type,
};
use crate::input::{TopLevelUser, bool32};
use crate::state::{global_registry, lock_mutex};

fn validate_action_state_query(
    core: &crate::state::InstanceCore,
    session: Session,
    info: &ActionStateGetInfo,
    expected_type: ActionType,
) -> Result<(u64, u64), XrResult> {
    let sess = core
        .sessions
        .get(&session.into_raw())
        .ok_or(XrResult::ERROR_HANDLE_INVALID)?;
    let def = core
        .actions
        .get(&info.action.into_raw())
        .ok_or(XrResult::ERROR_HANDLE_INVALID)?;
    if def.action_type != expected_type {
        return Err(XrResult::ERROR_ACTION_TYPE_MISMATCH);
    }
    if !sess.input.is_action_set_attached(def.action_set) {
        return Err(XrResult::ERROR_ACTIONSET_NOT_ATTACHED);
    }
    if info.subaction_path != Path::NULL {
        if core.paths.lookup_str(info.subaction_path).is_none() {
            return Err(XrResult::ERROR_PATH_INVALID);
        }
        if !def.subaction_paths.contains(&info.subaction_path) {
            return Err(XrResult::ERROR_PATH_UNSUPPORTED);
        }
    }
    Ok((info.action.into_raw(), info.subaction_path.into_raw()))
}

pub(crate) unsafe extern "system" fn xr_get_action_state_boolean(
    session: Session,
    get_info: *const ActionStateGetInfo,
    state: *mut ActionStateBoolean,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(get_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, ActionStateGetInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let Ok(out) = mut_checked(state) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(out.ty, ActionStateBoolean::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let core = lock_mutex(&entry.core);
        let key = match validate_action_state_query(&core, session, info, ActionType::BOOLEAN_INPUT)
        {
            Ok(k) => k,
            Err(e) => return e,
        };
        let st = core
            .sessions
            .get(&session.into_raw())
            .and_then(|s| s.input.bool_states.get(&key))
            .copied()
            .unwrap_or_default();
        out.current_state = bool32(st.current);
        out.changed_since_last_sync = bool32(st.changed_since_last_sync);
        out.last_change_time = st.last_change_time;
        out.is_active = bool32(st.is_active);
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_get_action_state_float(
    session: Session,
    get_info: *const ActionStateGetInfo,
    state: *mut ActionStateFloat,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(get_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, ActionStateGetInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let Ok(out) = mut_checked(state) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(out.ty, ActionStateFloat::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let core = lock_mutex(&entry.core);
        let key = match validate_action_state_query(&core, session, info, ActionType::FLOAT_INPUT) {
            Ok(k) => k,
            Err(e) => return e,
        };
        let st = core
            .sessions
            .get(&session.into_raw())
            .and_then(|s| s.input.float_states.get(&key))
            .copied()
            .unwrap_or_default();
        out.current_state = st.current;
        out.changed_since_last_sync = bool32(st.changed_since_last_sync);
        out.last_change_time = st.last_change_time;
        out.is_active = bool32(st.is_active);
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_get_action_state_vector2f(
    session: Session,
    get_info: *const ActionStateGetInfo,
    state: *mut ActionStateVector2f,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(get_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, ActionStateGetInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let Ok(out) = mut_checked(state) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(out.ty, ActionStateVector2f::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let core = lock_mutex(&entry.core);
        let key =
            match validate_action_state_query(&core, session, info, ActionType::VECTOR2F_INPUT) {
                Ok(k) => k,
                Err(e) => return e,
            };
        let st = core
            .sessions
            .get(&session.into_raw())
            .and_then(|s| s.input.vec2_states.get(&key))
            .copied()
            .unwrap_or_default();
        out.current_state = st.current;
        out.changed_since_last_sync = bool32(st.changed_since_last_sync);
        out.last_change_time = st.last_change_time;
        out.is_active = bool32(st.is_active);
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_get_action_state_pose(
    session: Session,
    get_info: *const ActionStateGetInfo,
    state: *mut ActionStatePose,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(get_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, ActionStateGetInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let Ok(out) = mut_checked(state) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(out.ty, ActionStatePose::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let core = lock_mutex(&entry.core);
        let key = match validate_action_state_query(&core, session, info, ActionType::POSE_INPUT) {
            Ok(k) => k,
            Err(e) => return e,
        };
        let active = core
            .sessions
            .get(&session.into_raw())
            .and_then(|s| s.input.pose_active.get(&key))
            .copied()
            .unwrap_or(false);
        out.is_active = bool32(active);
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_enumerate_bound_sources_for_action(
    session: Session,
    enumerate_info: *const BoundSourcesForActionEnumerateInfo,
    source_capacity_input: u32,
    source_count_output: *mut u32,
    sources: *mut Path,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(enumerate_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, BoundSourcesForActionEnumerateInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let bound_paths: Vec<Path> = {
            let core = lock_mutex(&entry.core);
            let Some(sess) = core.sessions.get(&session.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            let Some(def) = core.actions.get(&info.action.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            if !sess.input.is_action_set_attached(def.action_set) {
                return XrResult::ERROR_ACTIONSET_NOT_ATTACHED;
            }
            sess.input
                .active_bindings_for_action(
                    info.action,
                    Path::NULL,
                    &core.paths,
                    &core.suggested_bindings,
                )
                .into_iter()
                .map(|b| b.binding_path)
                .collect()
        };

        fill_two_call_slice(
            &bound_paths,
            source_capacity_input,
            source_count_output,
            sources,
        )
    })
}

pub(crate) unsafe extern "system" fn xr_get_input_source_localized_name(
    session: Session,
    get_info: *const InputSourceLocalizedNameGetInfo,
    buffer_capacity_input: u32,
    buffer_count_output: *mut u32,
    buffer: *mut c_char,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(get_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, InputSourceLocalizedNameGetInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if info.which_components.is_empty() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let localized = {
            let core = lock_mutex(&entry.core);
            let Some(sess) = core.sessions.get(&session.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            let Some(src_str) = core.paths.lookup_str(info.source_path) else {
                return XrResult::ERROR_PATH_INVALID;
            };
            let top_user = if src_str.starts_with("/user/hand/left") {
                Some(TopLevelUser::LeftHand)
            } else if src_str.starts_with("/user/hand/right") {
                Some(TopLevelUser::RightHand)
            } else if src_str.starts_with("/user/eyes_ext") {
                Some(TopLevelUser::EyesExt)
            } else {
                None
            };

            let mut parts: Vec<&str> = Vec::new();
            if info
                .which_components
                .contains(InputSourceLocalizedNameFlags::USER_PATH)
                && let Some(u) = top_user
            {
                parts.push(u.localized_name());
            }
            if info
                .which_components
                .contains(InputSourceLocalizedNameFlags::INTERACTION_PROFILE)
                && let Some(u) = top_user
                && let Some(profile) = sess.input.active_profiles.get(&u)
            {
                parts.push(profile.localized_name());
            }
            if info
                .which_components
                .contains(InputSourceLocalizedNameFlags::COMPONENT)
            {
                parts.push(src_str);
            }
            if parts.is_empty() {
                src_str.to_owned()
            } else {
                parts.join(" ")
            }
        };

        fill_two_call_c_str(
            &localized,
            buffer_capacity_input,
            buffer_count_output,
            buffer,
        )
    })
}

fn validate_haptic_action_query(
    core: &crate::state::InstanceCore,
    session: Session,
    info: &HapticActionInfo,
) -> Result<(), XrResult> {
    let sess = core
        .sessions
        .get(&session.into_raw())
        .ok_or(XrResult::ERROR_HANDLE_INVALID)?;
    let def = core
        .actions
        .get(&info.action.into_raw())
        .ok_or(XrResult::ERROR_HANDLE_INVALID)?;
    if def.action_type != ActionType::VIBRATION_OUTPUT {
        return Err(XrResult::ERROR_ACTION_TYPE_MISMATCH);
    }
    if !sess.input.is_action_set_attached(def.action_set) {
        return Err(XrResult::ERROR_ACTIONSET_NOT_ATTACHED);
    }
    if info.subaction_path != Path::NULL {
        if core.paths.lookup_str(info.subaction_path).is_none() {
            return Err(XrResult::ERROR_PATH_INVALID);
        }
        if !def.subaction_paths.contains(&info.subaction_path) {
            return Err(XrResult::ERROR_PATH_UNSUPPORTED);
        }
    }
    if sess.state != SessionState::FOCUSED {
        return Err(XrResult::SESSION_NOT_FOCUSED);
    }
    Ok(())
}

pub(crate) unsafe extern "system" fn xr_apply_haptic_feedback(
    session: Session,
    haptic_action_info: *const HapticActionInfo,
    haptic_feedback: *const HapticBaseHeader,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(haptic_action_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, HapticActionInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        let Ok(fb_base) = ref_checked(haptic_feedback) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(fb_base.ty, HapticVibration::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let vib_ptr = haptic_feedback.cast::<HapticVibration>();
        if !vib_ptr.is_aligned() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let vib = &*vib_ptr;
        if !vib.amplitude.is_finite()
            || !(0.0..=1.0).contains(&vib.amplitude)
            || !vib.frequency.is_finite()
            || vib.frequency < 0.0
        {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let core = lock_mutex(&entry.core);
        match validate_haptic_action_query(&core, session, info) {
            Ok(()) => XrResult::SUCCESS,
            Err(e) => e,
        }
    })
}

pub(crate) unsafe extern "system" fn xr_stop_haptic_feedback(
    session: Session,
    haptic_action_info: *const HapticActionInfo,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(haptic_action_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, HapticActionInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let core = lock_mutex(&entry.core);
        match validate_haptic_action_query(&core, session, info) {
            Ok(()) => XrResult::SUCCESS,
            Err(e) => e,
        }
    })
}
