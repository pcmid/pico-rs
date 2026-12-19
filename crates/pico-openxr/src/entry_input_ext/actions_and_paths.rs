use std::collections::{HashMap, HashSet};
use std::ffi::c_char;

use openxr_sys::{
    Action, ActionCreateInfo, ActionSet, ActionSetCreateInfo, ActionType, ActionsSyncInfo, Handle,
    Instance, InteractionProfileState, InteractionProfileSuggestedBinding, Path,
    Result as XrResult, Session, SessionActionSetsAttachInfo, SessionState,
};
use pico_ipc::time::MonotonicNs;

use crate::abi::{
    ffi_guard, fill_two_call_c_str, mut_checked, read_c_str, read_fixed_c_str, ref_checked,
    slice_checked, validate_struct_type,
};
use crate::input::{
    ActionSetState, ActionStateDef, InteractionProfileKind, SuggestedBindingEntry, TopLevelUser,
    resolve_profile_binding_path, validate_xr_identifier,
};
use crate::state::{alloc_raw_handle, global_registry, lock_mutex};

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
