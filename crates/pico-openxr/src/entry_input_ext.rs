//! OpenXR 1.x 输入/Action/触觉、Vulkan 扩展注入、`timespec` 转换与 26 关节手势追踪入口。

use std::collections::{HashMap, HashSet};
use std::ffi::c_char;
use std::ptr;

use openxr_sys::platform::{VkDevice, VkInstance, VkPhysicalDevice, VkResult};
use openxr_sys::{
    Action, ActionCreateInfo, ActionSet, ActionSetCreateInfo, ActionStateBoolean, ActionStateFloat,
    ActionStateGetInfo, ActionStatePose, ActionStateVector2f, ActionType, ActionsSyncInfo,
    BoundSourcesForActionEnumerateInfo, GraphicsRequirementsVulkanKHR, HandEXT,
    HandJointLocationsEXT, HandJointSetEXT, HandJointsLocateInfoEXT, HandTrackerCreateInfoEXT,
    HandTrackerEXT, Handle, HapticActionInfo, HapticBaseHeader, HapticVibration,
    InputSourceLocalizedNameFlags, InputSourceLocalizedNameGetInfo, Instance,
    InteractionProfileState, InteractionProfileSuggestedBinding, Path, Result as XrResult, Session,
    SessionActionSetsAttachInfo, SessionState, SystemId, Time, VulkanDeviceCreateInfoKHR,
    VulkanGraphicsDeviceGetInfoKHR, VulkanInstanceCreateInfoKHR,
};
use pico_ipc::time::MonotonicNs;

use crate::abi::{
    ffi_guard, fill_two_call_c_str, fill_two_call_slice, mut_checked, read_c_str, read_fixed_c_str,
    ref_checked, slice_checked, validate_struct_type,
};
use crate::entry::{resolve_space_in_world, validate_system_id};
use crate::hand::HandTrackerState;
use crate::input::{
    ActionSetState, ActionStateDef, InteractionProfileKind, SuggestedBindingEntry, TopLevelUser,
    bool32, resolve_profile_binding_path, validate_xr_identifier,
};
use crate::state::{alloc_raw_handle, global_registry, lock_mutex};
use crate::tracking::{timespec_to_xr_time, xr_time_to_timespec};
use crate::vulkan::{
    REQUIRED_VK_DEVICE_EXTENSIONS_STR, REQUIRED_VK_INSTANCE_EXTENSIONS_STR,
    create_vulkan_device_injected, create_vulkan_instance_injected,
    default_vulkan_graphics_requirements, select_vulkan_physical_device,
};

// =============================================================================
// Path 驻留与反向查询
// =============================================================================

pub(crate) unsafe extern "system" fn xr_string_to_path(
    instance: Instance,
    path_string: *const c_char,
    path_out: *mut Path,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(out_ref) = mut_checked(path_out) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        *out_ref = Path::NULL;

        let path_str = match read_c_str(path_string) {
            Ok(s) => s,
            Err(e) => return e,
        };

        let mut core = lock_mutex(&entry.core);
        match core.paths.intern(&path_str) {
            Ok(p) => {
                *out_ref = p;
                XrResult::SUCCESS
            }
            Err(e) => e,
        }
    })
}

pub(crate) unsafe extern "system" fn xr_path_to_string(
    instance: Instance,
    path: Path,
    buffer_capacity_input: u32,
    buffer_count_output: *mut u32,
    buffer: *mut c_char,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let owned = {
            let core = lock_mutex(&entry.core);
            match core.paths.lookup_str(path) {
                Some(s) => s.to_owned(),
                None => return XrResult::ERROR_PATH_INVALID,
            }
        };
        fill_two_call_c_str(&owned, buffer_capacity_input, buffer_count_output, buffer)
    })
}

// =============================================================================
// ActionSet / Action / Interaction Profile 绑定与同步
// =============================================================================

pub(crate) unsafe extern "system" fn xr_create_action_set(
    instance: Instance,
    create_info: *const ActionSetCreateInfo,
    action_set_out: *mut ActionSet,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(out_ref) = mut_checked(action_set_out) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        *out_ref = ActionSet::NULL;

        let Ok(info) = ref_checked(create_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, ActionSetCreateInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let name = match read_fixed_c_str(&info.action_set_name) {
            Ok(s) => s,
            Err(e) => return e,
        };
        if let Err(e) = validate_xr_identifier(&name) {
            return e;
        }
        let localized_name = match read_fixed_c_str(&info.localized_action_set_name) {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => return XrResult::ERROR_LOCALIZED_NAME_INVALID,
            Err(e) => return e,
        };

        let set_raw = alloc_raw_handle();
        let handle = ActionSet::from_raw(set_raw);
        {
            let mut core = lock_mutex(&entry.core);
            if core.action_sets.values().any(|s| s.name == name) {
                return XrResult::ERROR_NAME_DUPLICATED;
            }
            if core
                .action_sets
                .values()
                .any(|s| s.localized_name == localized_name)
            {
                return XrResult::ERROR_LOCALIZED_NAME_DUPLICATED;
            }
            core.action_sets.insert(
                set_raw,
                ActionSetState {
                    handle,
                    name,
                    localized_name,
                    priority: info.priority,
                    actions: Vec::new(),
                },
            );
        }
        lock_mutex(global_registry()).register_action_set(set_raw, instance.into_raw());
        *out_ref = handle;
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_destroy_action_set(action_set: ActionSet) -> XrResult {
    ffi_guard(|| {
        let entry = match lock_mutex(global_registry()).instance_for_action_set(action_set) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let set_raw = action_set.into_raw();
        let child_actions = {
            let mut core = lock_mutex(&entry.core);
            let Some(removed) = core.action_sets.remove(&set_raw) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            for a in &removed.actions {
                core.actions.remove(&a.into_raw());
            }
            removed.actions
        };
        let mut reg = lock_mutex(global_registry());
        reg.unregister_action_set(set_raw);
        for a in child_actions {
            reg.unregister_action(a.into_raw());
        }
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_create_action(
    action_set: ActionSet,
    create_info: *const ActionCreateInfo,
    action_out: *mut Action,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_action_set(action_set) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(out_ref) = mut_checked(action_out) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        *out_ref = Action::NULL;

        let Ok(info) = ref_checked(create_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, ActionCreateInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if !matches!(
            info.action_type,
            ActionType::BOOLEAN_INPUT
                | ActionType::FLOAT_INPUT
                | ActionType::VECTOR2F_INPUT
                | ActionType::POSE_INPUT
                | ActionType::VIBRATION_OUTPUT
        ) {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let name = match read_fixed_c_str(&info.action_name) {
            Ok(s) => s,
            Err(e) => return e,
        };
        if let Err(e) = validate_xr_identifier(&name) {
            return e;
        }
        let localized_name = match read_fixed_c_str(&info.localized_action_name) {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => return XrResult::ERROR_LOCALIZED_NAME_INVALID,
            Err(e) => return e,
        };

        let sub_slice = match slice_checked(info.subaction_paths, info.count_subaction_paths) {
            Ok(s) => s,
            Err(e) => return e,
        };

        let action_raw = alloc_raw_handle();
        let handle = Action::from_raw(action_raw);
        let inst_raw = {
            let mut core = lock_mutex(&entry.core);
            if core.any_session_has_attached_action_sets() {
                return XrResult::ERROR_ACTIONSETS_ALREADY_ATTACHED;
            }

            let mut seen_subs = HashSet::new();
            for &sub in sub_slice {
                if core.paths.lookup_str(sub).is_none() {
                    return XrResult::ERROR_PATH_INVALID;
                }
                if !seen_subs.insert(sub.into_raw()) {
                    return XrResult::ERROR_VALIDATION_FAILURE;
                }
            }

            let inst_raw = core.handle.into_raw();
            let Some(existing_actions) = core
                .action_sets
                .get(&action_set.into_raw())
                .map(|s| s.actions.clone())
            else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            for a in existing_actions {
                if let Some(def) = core.actions.get(&a.into_raw()) {
                    if def.name == name {
                        return XrResult::ERROR_NAME_DUPLICATED;
                    }
                    if def.localized_name == localized_name {
                        return XrResult::ERROR_LOCALIZED_NAME_DUPLICATED;
                    }
                }
            }

            if let Some(set_state) = core.action_sets.get_mut(&action_set.into_raw()) {
                set_state.actions.push(handle);
            }
            core.actions.insert(
                action_raw,
                ActionStateDef {
                    handle,
                    action_set,
                    name,
                    localized_name,
                    action_type: info.action_type,
                    subaction_paths: sub_slice.to_vec(),
                },
            );
            inst_raw
        };
        lock_mutex(global_registry()).register_action(action_raw, inst_raw);
        *out_ref = handle;
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_destroy_action(action: Action) -> XrResult {
    ffi_guard(|| {
        let entry = match lock_mutex(global_registry()).instance_for_action(action) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let action_raw = action.into_raw();
        {
            let mut core = lock_mutex(&entry.core);
            let Some(removed) = core.actions.remove(&action_raw) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            if let Some(set_state) = core.action_sets.get_mut(&removed.action_set.into_raw()) {
                set_state.actions.retain(|&a| a != action);
            }
        }
        lock_mutex(global_registry()).unregister_action(action_raw);
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_suggest_interaction_profile_bindings(
    instance: Instance,
    suggested_bindings: *const InteractionProfileSuggestedBinding,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(suggested_bindings) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, InteractionProfileSuggestedBinding::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if info.count_suggested_bindings == 0 {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let bindings = match slice_checked(info.suggested_bindings, info.count_suggested_bindings) {
            Ok(s) => s,
            Err(e) => return e,
        };

        let mut core = lock_mutex(&entry.core);
        if core.any_session_has_attached_action_sets() {
            return XrResult::ERROR_ACTIONSETS_ALREADY_ATTACHED;
        }

        let Some(profile_str) = core.paths.lookup_str(info.interaction_profile) else {
            return XrResult::ERROR_PATH_INVALID;
        };
        let Some(profile) = InteractionProfileKind::from_path_str(profile_str) else {
            return XrResult::ERROR_PATH_UNSUPPORTED;
        };
        if !core.enabled_extensions.supports_profile(profile) {
            return XrResult::ERROR_PATH_UNSUPPORTED;
        }

        let mut parsed = Vec::with_capacity(bindings.len());
        for b in bindings {
            let Some(action_def) = core.actions.get(&b.action.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            let Some(binding_str) = core.paths.lookup_str(b.binding) else {
                return XrResult::ERROR_PATH_INVALID;
            };
            let Some((top_level_user, source)) = resolve_profile_binding_path(profile, binding_str)
            else {
                return XrResult::ERROR_PATH_UNSUPPORTED;
            };
            if !source.is_compatible_with_action_type(action_def.action_type) {
                return XrResult::ERROR_PATH_UNSUPPORTED;
            }
            if !action_def.subaction_paths.is_empty() {
                let top_matches = action_def.subaction_paths.iter().any(|&sub| {
                    core.paths
                        .lookup_str(sub)
                        .and_then(TopLevelUser::from_path_str)
                        == Some(top_level_user)
                });
                if !top_matches {
                    return XrResult::ERROR_PATH_UNSUPPORTED;
                }
            }
            parsed.push(SuggestedBindingEntry {
                action: b.action,
                binding_path: b.binding,
                binding_path_str: binding_str.to_owned(),
                top_level_user,
                source,
            });
        }

        core.suggested_bindings.insert(profile, parsed);
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_attach_session_action_sets(
    session: Session,
    attach_info: *const SessionActionSetsAttachInfo,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(attach_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, SessionActionSetsAttachInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if info.count_action_sets == 0 {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let sets = match slice_checked(info.action_sets, info.count_action_sets) {
            Ok(s) => s,
            Err(e) => return e,
        };

        let mut core = lock_mutex(&entry.core);
        for &set_handle in sets {
            if !core.action_sets.contains_key(&set_handle.into_raw()) {
                return XrResult::ERROR_HANDLE_INVALID;
            }
        }
        if core
            .sessions
            .get(&session.into_raw())
            .is_none_or(|s| s.input.is_attached())
        {
            return if core.sessions.contains_key(&session.into_raw()) {
                XrResult::ERROR_ACTIONSETS_ALREADY_ATTACHED
            } else {
                XrResult::ERROR_HANDLE_INVALID
            };
        }

        let suggested_clone = core.suggested_bindings.clone();
        let actions_clone = core.actions.clone();
        if let Some(sess) = core.sessions.get_mut(&session.into_raw()) {
            sess.input.attached_action_sets = sets.to_vec();
            sess.input
                .select_active_profiles(&suggested_clone, &actions_clone);
        }
        core.push_interaction_profile_changed(session);
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_get_current_interaction_profile(
    session: Session,
    top_level_user_path: Path,
    interaction_profile: *mut InteractionProfileState,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(out) = mut_checked(interaction_profile) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(out.ty, InteractionProfileState::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let mut core = lock_mutex(&entry.core);
        let Some(user_str) = core.paths.lookup_str(top_level_user_path) else {
            return XrResult::ERROR_PATH_INVALID;
        };
        let Some(top_user) = TopLevelUser::from_path_str(user_str) else {
            return XrResult::ERROR_PATH_UNSUPPORTED;
        };

        let active_profile = {
            let Some(sess) = core.sessions.get(&session.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            if !sess.input.is_attached() {
                return XrResult::ERROR_ACTIONSET_NOT_ATTACHED;
            }
            sess.input.active_profiles.get(&top_user).copied()
        };

        out.interaction_profile = match active_profile {
            Some(profile) => match core.paths.intern(profile.path_str()) {
                Ok(p) => p,
                Err(e) => return e,
            },
            None => Path::NULL,
        };
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_sync_actions(
    session: Session,
    sync_info: *const ActionsSyncInfo,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(sync_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, ActionsSyncInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let active_sets_slice =
            match slice_checked(info.active_action_sets, info.count_active_action_sets) {
                Ok(s) => s,
                Err(e) => return e,
            };

        let frame = entry.shm.read_latest_pose();
        let sync_time = frame
            .as_ref()
            .map_or_else(MonotonicNs::now, |f| f.sample_time);

        let mut core = lock_mutex(&entry.core);
        let session_state = match core.sessions.get(&session.into_raw()) {
            Some(s) => s.state,
            None => return XrResult::ERROR_HANDLE_INVALID,
        };

        let mut active_set_filters: HashMap<u64, HashSet<u64>> =
            HashMap::with_capacity(active_sets_slice.len());
        for aas in active_sets_slice {
            if !core.action_sets.contains_key(&aas.action_set.into_raw()) {
                return XrResult::ERROR_HANDLE_INVALID;
            }
            if aas.subaction_path != Path::NULL
                && core.paths.lookup_str(aas.subaction_path).is_none()
            {
                return XrResult::ERROR_PATH_INVALID;
            }
            let attached = core
                .sessions
                .get(&session.into_raw())
                .is_some_and(|s| s.input.is_action_set_attached(aas.action_set));
            if !attached {
                return XrResult::ERROR_ACTIONSET_NOT_ATTACHED;
            }
            active_set_filters
                .entry(aas.action_set.into_raw())
                .or_default()
                .insert(aas.subaction_path.into_raw());
        }

        if session_state != SessionState::FOCUSED {
            return XrResult::SESSION_NOT_FOCUSED;
        }

        let actions_clone = core.actions.clone();
        let suggested_clone = core.suggested_bindings.clone();
        // 暂借 `paths` 与 `sessions` 互斥字段：按结构体字段拆分可变借用。
        let crate::state::InstanceCore {
            ref paths,
            ref mut sessions,
            ..
        } = *core;
        if let Some(sess) = sessions.get_mut(&session.into_raw()) {
            sess.input.sync_from_frame(
                &active_set_filters,
                frame.as_ref(),
                sync_time,
                paths,
                &actions_clone,
                &suggested_clone,
            );
        }

        XrResult::SUCCESS
    })
}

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

// =============================================================================
// XR_KHR_vulkan_enable & XR_KHR_vulkan_enable2
// =============================================================================

pub(crate) unsafe extern "system" fn xr_get_vulkan_instance_extensions_khr(
    instance: Instance,
    system_id: SystemId,
    buffer_capacity_input: u32,
    buffer_count_output: *mut u32,
    buffer: *mut c_char,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        if let Err(e) = validate_system_id(&lock_mutex(&entry.core), system_id) {
            return e;
        }
        fill_two_call_c_str(
            REQUIRED_VK_INSTANCE_EXTENSIONS_STR,
            buffer_capacity_input,
            buffer_count_output,
            buffer,
        )
    })
}

pub(crate) unsafe extern "system" fn xr_get_vulkan_device_extensions_khr(
    instance: Instance,
    system_id: SystemId,
    buffer_capacity_input: u32,
    buffer_count_output: *mut u32,
    buffer: *mut c_char,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        if let Err(e) = validate_system_id(&lock_mutex(&entry.core), system_id) {
            return e;
        }
        fill_two_call_c_str(
            REQUIRED_VK_DEVICE_EXTENSIONS_STR,
            buffer_capacity_input,
            buffer_count_output,
            buffer,
        )
    })
}

pub(crate) unsafe extern "system" fn xr_get_vulkan_graphics_requirements_khr(
    instance: Instance,
    system_id: SystemId,
    graphics_requirements: *mut GraphicsRequirementsVulkanKHR,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(req_out) = mut_checked(graphics_requirements) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(req_out.ty, GraphicsRequirementsVulkanKHR::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let mut core = lock_mutex(&entry.core);
        if let Err(e) = validate_system_id(&core, system_id) {
            return e;
        }
        let defaults = default_vulkan_graphics_requirements();
        req_out.min_api_version_supported = defaults.min_api_version_supported;
        req_out.max_api_version_supported = defaults.max_api_version_supported;
        core.vulkan_graphics_requirements_queried = true;
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_get_vulkan_graphics_requirements2_khr(
    instance: Instance,
    system_id: SystemId,
    graphics_requirements: *mut GraphicsRequirementsVulkanKHR,
) -> XrResult {
    unsafe { xr_get_vulkan_graphics_requirements_khr(instance, system_id, graphics_requirements) }
}

pub(crate) unsafe extern "system" fn xr_get_vulkan_graphics_device_khr(
    instance: Instance,
    system_id: SystemId,
    vk_instance: VkInstance,
    vk_physical_device: *mut VkPhysicalDevice,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(dev_out) = mut_checked(vk_physical_device) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        *dev_out = ptr::null();
        if vk_instance.is_null() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let gipa = {
            let mut core = lock_mutex(&entry.core);
            if let Err(e) = validate_system_id(&core, system_id) {
                return e;
            }
            core.cached_vk_instance = Some(vk_instance);
            match core.resolve_vk_gipa() {
                Some(f) => f,
                None => return XrResult::ERROR_RUNTIME_FAILURE,
            }
        };

        match select_vulkan_physical_device(gipa, vk_instance) {
            Ok((phys, _uuid)) => {
                *dev_out = phys;
                XrResult::SUCCESS
            }
            Err(e) => e,
        }
    })
}

pub(crate) unsafe extern "system" fn xr_create_vulkan_instance_khr(
    instance: Instance,
    create_info: *const VulkanInstanceCreateInfoKHR,
    vulkan_instance: *mut VkInstance,
    vulkan_result: *mut VkResult,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(create_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, VulkanInstanceCreateInfoKHR::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let Ok(vk_inst_out) = mut_checked(vulkan_instance) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        let Ok(vk_res_out) = mut_checked(vulkan_result) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        let Some(gipa) = info.pfn_get_instance_proc_addr else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };

        {
            let core = lock_mutex(&entry.core);
            if let Err(e) = validate_system_id(&core, info.system_id) {
                return e;
            }
        }

        match create_vulkan_instance_injected(gipa, info.vulkan_create_info, info.vulkan_allocator)
        {
            Ok((created_inst, vk_res)) => {
                *vk_inst_out = created_inst;
                *vk_res_out = vk_res;
                let mut core = lock_mutex(&entry.core);
                core.cached_vk_gipa = Some(gipa);
                if !created_inst.is_null() {
                    core.cached_vk_instance = Some(created_inst);
                }
                XrResult::SUCCESS
            }
            Err(e) => e,
        }
    })
}

pub(crate) unsafe extern "system" fn xr_get_vulkan_graphics_device2_khr(
    instance: Instance,
    get_info: *const VulkanGraphicsDeviceGetInfoKHR,
    vulkan_physical_device: *mut VkPhysicalDevice,
) -> XrResult {
    ffi_guard(|| unsafe {
        let Ok(info) = ref_checked(get_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, VulkanGraphicsDeviceGetInfoKHR::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        xr_get_vulkan_graphics_device_khr(
            instance,
            info.system_id,
            info.vulkan_instance,
            vulkan_physical_device,
        )
    })
}

pub(crate) unsafe extern "system" fn xr_create_vulkan_device_khr(
    instance: Instance,
    create_info: *const VulkanDeviceCreateInfoKHR,
    vulkan_device: *mut VkDevice,
    vulkan_result: *mut VkResult,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(create_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, VulkanDeviceCreateInfoKHR::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let Ok(vk_dev_out) = mut_checked(vulkan_device) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        let Ok(vk_res_out) = mut_checked(vulkan_result) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        let Some(gipa) = info.pfn_get_instance_proc_addr else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };

        let cached_vk_instance = {
            let mut core = lock_mutex(&entry.core);
            if let Err(e) = validate_system_id(&core, info.system_id) {
                return e;
            }
            core.cached_vk_gipa = Some(gipa);
            core.cached_vk_instance.unwrap_or(ptr::null())
        };

        match create_vulkan_device_injected(
            gipa,
            cached_vk_instance,
            info.vulkan_physical_device,
            info.vulkan_create_info,
            info.vulkan_allocator,
        ) {
            Ok((created_dev, vk_res)) => {
                *vk_dev_out = created_dev;
                *vk_res_out = vk_res;
                XrResult::SUCCESS
            }
            Err(e) => e,
        }
    })
}

// =============================================================================
// XR_KHR_convert_timespec_time（CLOCK_MONOTONIC <-> XrTime 双向无损）
// =============================================================================

pub(crate) unsafe extern "system" fn xr_convert_time_to_timespec_time_khr(
    instance: Instance,
    time: Time,
    timespec_time: *mut libc::timespec,
) -> XrResult {
    ffi_guard(|| unsafe {
        if lock_mutex(global_registry())
            .get_instance(instance)
            .is_err()
        {
            return XrResult::ERROR_HANDLE_INVALID;
        }
        let Ok(out) = mut_checked(timespec_time) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        match xr_time_to_timespec(time) {
            Ok(ts) => {
                *out = ts;
                XrResult::SUCCESS
            }
            Err(e) => e,
        }
    })
}

pub(crate) unsafe extern "system" fn xr_convert_timespec_time_to_time_khr(
    instance: Instance,
    timespec_time: *const libc::timespec,
    time_out: *mut Time,
) -> XrResult {
    ffi_guard(|| unsafe {
        if lock_mutex(global_registry())
            .get_instance(instance)
            .is_err()
        {
            return XrResult::ERROR_HANDLE_INVALID;
        }
        let Ok(ts) = ref_checked(timespec_time) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        let Ok(out) = mut_checked(time_out) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        match timespec_to_xr_time(ts) {
            Ok(t) => {
                *out = t;
                XrResult::SUCCESS
            }
            Err(e) => e,
        }
    })
}

// =============================================================================
// XR_EXT_hand_tracking（26 关节手势追踪）
// =============================================================================

pub(crate) unsafe extern "system" fn xr_create_hand_tracker_ext(
    session: Session,
    create_info: *const HandTrackerCreateInfoEXT,
    hand_tracker_out: *mut HandTrackerEXT,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(out_ref) = mut_checked(hand_tracker_out) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        *out_ref = HandTrackerEXT::NULL;

        let Ok(info) = ref_checked(create_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, HandTrackerCreateInfoEXT::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if info.hand != HandEXT::LEFT && info.hand != HandEXT::RIGHT {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if info.hand_joint_set != HandJointSetEXT::DEFAULT {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let tracker_raw = alloc_raw_handle();
        let handle = HandTrackerEXT::from_raw(tracker_raw);
        let inst_raw = {
            let mut core = lock_mutex(&entry.core);
            if !core.enabled_extensions.ext_hand_tracking {
                return XrResult::ERROR_FUNCTION_UNSUPPORTED;
            }
            let inst_raw = core.handle.into_raw();
            let Some(sess) = core.sessions.get_mut(&session.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            sess.hand_trackers.push(tracker_raw);
            core.hand_trackers.insert(
                tracker_raw,
                HandTrackerState::new(handle, session.into_raw(), info.hand),
            );
            inst_raw
        };
        lock_mutex(global_registry()).register_hand_tracker(tracker_raw, inst_raw);
        *out_ref = handle;
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_destroy_hand_tracker_ext(
    hand_tracker: HandTrackerEXT,
) -> XrResult {
    ffi_guard(|| {
        let entry = match lock_mutex(global_registry()).instance_for_hand_tracker(hand_tracker) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let raw = hand_tracker.into_raw();
        {
            let mut core = lock_mutex(&entry.core);
            let Some(removed) = core.hand_trackers.remove(&raw) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            if let Some(sess) = core.sessions.get_mut(&removed.session_raw) {
                sess.hand_trackers.retain(|&id| id != raw);
            }
        }
        lock_mutex(global_registry()).unregister_hand_tracker(raw);
        XrResult::SUCCESS
    })
}

pub(crate) unsafe extern "system" fn xr_locate_hand_joints_ext(
    hand_tracker: HandTrackerEXT,
    locate_info: *const HandJointsLocateInfoEXT,
    locations: *mut HandJointLocationsEXT,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_hand_tracker(hand_tracker) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(locate_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, HandJointsLocateInfoEXT::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if info.time.as_nanos() <= 0 {
            return XrResult::ERROR_TIME_INVALID;
        }
        let Ok(locs) = mut_checked(locations) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(locs.ty, HandJointLocationsEXT::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let target_time = MonotonicNs::from_raw_ns(info.time.as_nanos());
        let frame = entry.shm.read_latest_pose();
        let optical = entry.shm.read_optical_config();

        let mut core = lock_mutex(&entry.core);
        let tracker_session_raw = match core.hand_trackers.get(&hand_tracker.into_raw()) {
            Some(t) => t.session_raw,
            None => return XrResult::ERROR_HANDLE_INVALID,
        };
        let Some(&base_st) = core.spaces.get(&info.base_space.into_raw()) else {
            return XrResult::ERROR_HANDLE_INVALID;
        };
        if base_st.session_raw != tracker_session_raw {
            return XrResult::ERROR_HANDLE_INVALID;
        }
        let (base_world, _) = resolve_space_in_world(
            &core,
            base_st,
            frame.as_ref(),
            optical.as_ref(),
            target_time,
        );

        let Some(tracker) = core.hand_trackers.get_mut(&hand_tracker.into_raw()) else {
            return XrResult::ERROR_HANDLE_INVALID;
        };
        tracker.locate_joints(frame.as_ref(), target_time, base_world, locs)
    })
}
