use openxr_sys::{
    Extent2Df, EyeGazeSampleTimeEXT, Handle, ReferenceSpaceCreateInfo, ReferenceSpaceType,
    Result as XrResult, Session, Space, SpaceLocation, SpaceVelocity, Time,
};
use pico_ipc::shm::{
    OPTICAL_FLAG_FLOOR_HEIGHT_VALID, OpticalConfigData, PoseFrameData, Posef, Vec3f,
};
use pico_ipc::time::MonotonicNs;

use crate::abi::{
    ffi_guard, fill_two_call_slice, find_out_next_chain, mut_checked, ref_checked,
    validate_struct_type,
};
use crate::input::{BindingSource, resolve_pose_target_in_world};
use crate::state::{
    InstanceCore, SessionStateEntry, SpaceKind, SpaceState, alloc_raw_handle, global_registry,
    lock_mutex,
};
use crate::tracking::{
    IDENTITY_QUAT, POSE_FLAGS_TRACKED, ResolvedSpaceState, apply_local_offset,
    compute_relative_space, pose_mul, resolve_motion_pose, shm_pose_to_xr, shm_vec3_to_xr,
    xr_pose_is_valid, xr_pose_to_shm,
};

// =============================================================================
// Space 管理与追踪定位
// =============================================================================

pub(super) unsafe extern "system" fn xr_enumerate_reference_spaces(
    session: Session,
    space_capacity_input: u32,
    space_count_output: *mut u32,
    spaces: *mut ReferenceSpaceType,
) -> XrResult {
    ffi_guard(|| unsafe {
        if lock_mutex(global_registry())
            .instance_for_session(session)
            .is_err()
        {
            return XrResult::ERROR_HANDLE_INVALID;
        }
        let supported = [
            ReferenceSpaceType::VIEW,
            ReferenceSpaceType::LOCAL,
            ReferenceSpaceType::STAGE,
            ReferenceSpaceType::LOCAL_FLOOR,
        ];
        fill_two_call_slice(&supported, space_capacity_input, space_count_output, spaces)
    })
}

pub(super) unsafe extern "system" fn xr_create_reference_space(
    session: Session,
    create_info: *const ReferenceSpaceCreateInfo,
    space_out: *mut Space,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(out_ref) = mut_checked(space_out) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        *out_ref = Space::NULL;

        let Ok(info) = ref_checked(create_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, ReferenceSpaceCreateInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if !matches!(
            info.reference_space_type,
            ReferenceSpaceType::VIEW
                | ReferenceSpaceType::LOCAL
                | ReferenceSpaceType::STAGE
                | ReferenceSpaceType::LOCAL_FLOOR
        ) {
            return XrResult::ERROR_REFERENCE_SPACE_UNSUPPORTED;
        }
        if !xr_pose_is_valid(info.pose_in_reference_space) {
            return XrResult::ERROR_POSE_INVALID;
        }

        let space_raw = alloc_raw_handle();
        let handle = Space::from_raw(space_raw);
        let inst_raw = {
            let mut core = lock_mutex(&entry.core);
            let inst_raw = core.handle.into_raw();
            let Some(sess) = core.sessions.get_mut(&session.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            sess.spaces.push(space_raw);
            core.spaces.insert(
                space_raw,
                SpaceState {
                    session_raw: session.into_raw(),
                    kind: SpaceKind::Reference {
                        reference_type: info.reference_space_type,
                        pose_in_reference_space: xr_pose_to_shm(info.pose_in_reference_space),
                    },
                },
            );
            inst_raw
        };
        lock_mutex(global_registry()).register_space(space_raw, inst_raw);
        *out_ref = handle;
        XrResult::SUCCESS
    })
}

pub(super) unsafe extern "system" fn xr_get_reference_space_bounds_rect(
    session: Session,
    reference_space_type: ReferenceSpaceType,
    bounds: *mut Extent2Df,
) -> XrResult {
    ffi_guard(|| unsafe {
        if lock_mutex(global_registry())
            .instance_for_session(session)
            .is_err()
        {
            return XrResult::ERROR_HANDLE_INVALID;
        }
        let Ok(out) = mut_checked(bounds) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if !matches!(
            reference_space_type,
            ReferenceSpaceType::VIEW
                | ReferenceSpaceType::LOCAL
                | ReferenceSpaceType::STAGE
                | ReferenceSpaceType::LOCAL_FLOOR
        ) {
            return XrResult::ERROR_REFERENCE_SPACE_UNSUPPORTED;
        }
        if reference_space_type == ReferenceSpaceType::STAGE {
            out.width = 2.0;
            out.height = 2.0;
            XrResult::SUCCESS
        } else {
            out.width = 0.0;
            out.height = 0.0;
            XrResult::SPACE_BOUNDS_UNAVAILABLE
        }
    })
}

pub(super) unsafe extern "system" fn xr_create_action_space(
    session: Session,
    create_info: *const openxr_sys::ActionSpaceCreateInfo,
    space_out: *mut Space,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(out_ref) = mut_checked(space_out) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        *out_ref = Space::NULL;

        let Ok(info) = ref_checked(create_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, openxr_sys::ActionSpaceCreateInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if !xr_pose_is_valid(info.pose_in_action_space) {
            return XrResult::ERROR_POSE_INVALID;
        }

        let space_raw = alloc_raw_handle();
        let handle = Space::from_raw(space_raw);
        let inst_raw = {
            let mut core = lock_mutex(&entry.core);
            let inst_raw = core.handle.into_raw();
            let Some(action_def) = core.actions.get(&info.action.into_raw()).cloned() else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            if action_def.action_type != openxr_sys::ActionType::POSE_INPUT {
                return XrResult::ERROR_ACTION_TYPE_MISMATCH;
            }
            if info.subaction_path != openxr_sys::Path::NULL
                && !action_def.subaction_paths.contains(&info.subaction_path)
            {
                return XrResult::ERROR_PATH_UNSUPPORTED;
            }

            let Some(sess) = core.sessions.get_mut(&session.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            sess.spaces.push(space_raw);
            core.spaces.insert(
                space_raw,
                SpaceState {
                    session_raw: session.into_raw(),
                    kind: SpaceKind::Action {
                        action: info.action,
                        subaction_path: info.subaction_path,
                        pose_in_action_space: xr_pose_to_shm(info.pose_in_action_space),
                    },
                },
            );
            inst_raw
        };
        lock_mutex(global_registry()).register_space(space_raw, inst_raw);
        *out_ref = handle;
        XrResult::SUCCESS
    })
}

pub(crate) fn resolve_space_in_world(
    core: &InstanceCore,
    space_state: SpaceState,
    frame: Option<&PoseFrameData>,
    optical: Option<&OpticalConfigData>,
    target_time: MonotonicNs,
) -> (ResolvedSpaceState, Option<MonotonicNs>) {
    match space_state.kind {
        SpaceKind::Reference {
            reference_type,
            pose_in_reference_space,
        } => match reference_type {
            ReferenceSpaceType::VIEW => {
                let Some(frame) = frame else {
                    return (ResolvedSpaceState::untracked(), None);
                };
                let hmd = resolve_motion_pose(&frame.hmd);
                (apply_local_offset(hmd, pose_in_reference_space), None)
            }
            ReferenceSpaceType::LOCAL => {
                // 头显上报的 6DoF 世界位姿以地面为 Y=0；LOCAL 参考空间原点在地面上方 `floor_height_meters` 处
                // （由 `UpdateLocalSpaceHeightEvent` 实时下发），从而使头显相对 LOCAL 的高度归零到起始眼高。
                let floor_h = optical
                    .filter(|o| {
                        (o.flags & OPTICAL_FLAG_FLOOR_HEIGHT_VALID) != 0
                            && o.floor_height_meters.is_finite()
                            && o.floor_height_meters.abs() <= 5.0
                    })
                    .map_or(0.0, |o| o.floor_height_meters);
                let local_origin = Posef {
                    orientation: IDENTITY_QUAT,
                    position: Vec3f {
                        x: 0.0,
                        y: floor_h,
                        z: 0.0,
                    },
                };
                (
                    ResolvedSpaceState::static_pose(pose_mul(
                        local_origin,
                        pose_in_reference_space,
                    )),
                    None,
                )
            }
            ReferenceSpaceType::STAGE | ReferenceSpaceType::LOCAL_FLOOR => (
                ResolvedSpaceState::static_pose(pose_in_reference_space),
                None,
            ),
            _ => (ResolvedSpaceState::untracked(), None),
        },
        SpaceKind::Action {
            action,
            subaction_path,
            pose_in_action_space,
        } => {
            let Some(frame) = frame else {
                return (ResolvedSpaceState::untracked(), None);
            };
            let Some(sess) = core.sessions.get(&space_state.session_raw) else {
                return (ResolvedSpaceState::untracked(), None);
            };
            let bindings = sess.input.active_bindings_for_action(
                action,
                subaction_path,
                &core.paths,
                &core.suggested_bindings,
            );
            for b in bindings {
                if let BindingSource::Pose(target) = b.source {
                    let (base_pose, eye_sample_time) =
                        resolve_pose_target_in_world(target, frame, target_time);
                    if !base_pose.location_flags.is_empty() {
                        return (
                            apply_local_offset(base_pose, pose_in_action_space),
                            eye_sample_time,
                        );
                    }
                }
            }
            (ResolvedSpaceState::untracked(), None)
        }
    }
}

/// 在 `[xrWaitFrame .. xrEndFrame]` 活跃渲染帧内按 `target_time` 复用同一份位姿快照，
/// 消除同帧 `xrLocateSpace` / `xrLocateViews` / `xrEndFrame` 多次读 SHM 造成的跨包位姿跳变与 60B 包头失配；
/// 若最新 SHM 为 `None`（会话已清空）或最新帧已处于追踪丢失（不含 `POSE_FLAGS_TRACKED`），立即返回最新失锁状态。
pub(super) fn resolve_session_pose_snapshot(
    sess: Option<&mut SessionStateEntry>,
    target_time: MonotonicNs,
    latest_shm_pose: Option<PoseFrameData>,
) -> Option<PoseFrameData> {
    let latest = latest_shm_pose?;
    if (latest.hmd.flags & POSE_FLAGS_TRACKED) != POSE_FLAGS_TRACKED {
        return Some(latest);
    }
    let Some(sess) = sess else {
        return Some(latest);
    };
    if sess.pending_waited_frames > 0 || sess.frame_begun {
        if let Some(&locked) = sess.find_located_pose(target_time)
            && (locked.hmd.flags & POSE_FLAGS_TRACKED) == POSE_FLAGS_TRACKED
        {
            return Some(locked);
        }
        sess.record_located_pose(target_time, latest);
    }
    Some(latest)
}

pub(super) unsafe extern "system" fn xr_locate_space(
    space: Space,
    base_space: Space,
    time: Time,
    location: *mut SpaceLocation,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_space(space) {
            Ok(e) => e,
            Err(e) => return e,
        };
        if time.as_nanos() <= 0 {
            return XrResult::ERROR_TIME_INVALID;
        }
        let Ok(loc) = mut_checked(location) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(loc.ty, SpaceLocation::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let target_time = MonotonicNs::from_raw_ns(time.as_nanos());
        let latest_frame = entry.shm.read_latest_pose();
        let optical = entry.shm.read_optical_config();

        let (rel, eye_sample_time, ext_eye_enabled) = {
            let mut core = lock_mutex(&entry.core);
            let Some(&space_st) = core.spaces.get(&space.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            let Some(&base_st) = core.spaces.get(&base_space.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            if space_st.session_raw != base_st.session_raw {
                return XrResult::ERROR_HANDLE_INVALID;
            }
            let frame = resolve_session_pose_snapshot(
                core.sessions.get_mut(&space_st.session_raw),
                target_time,
                latest_frame,
            );
            let (target_world, eye_ts) = resolve_space_in_world(
                &core,
                space_st,
                frame.as_ref(),
                optical.as_ref(),
                target_time,
            );
            let (base_world, _) = resolve_space_in_world(
                &core,
                base_st,
                frame.as_ref(),
                optical.as_ref(),
                target_time,
            );
            (
                compute_relative_space(target_world, base_world),
                eye_ts,
                core.enabled_extensions.ext_eye_gaze_interaction,
            )
        };

        loc.location_flags = rel.location_flags;
        loc.pose = shm_pose_to_xr(rel.pose);

        match find_out_next_chain(loc.next, SpaceVelocity::TYPE) {
            Ok(Some(node)) => {
                let vel_ptr = node.cast::<SpaceVelocity>();
                if !vel_ptr.is_aligned() {
                    return XrResult::ERROR_VALIDATION_FAILURE;
                }
                let vel = &mut *vel_ptr;
                vel.velocity_flags = rel.velocity_flags;
                vel.linear_velocity = shm_vec3_to_xr(rel.linear_velocity);
                vel.angular_velocity = shm_vec3_to_xr(rel.angular_velocity);
            }
            Ok(None) => {}
            Err(e) => return e,
        }

        if ext_eye_enabled && let Some(sample_t) = eye_sample_time {
            match find_out_next_chain(loc.next, EyeGazeSampleTimeEXT::TYPE) {
                Ok(Some(node)) => {
                    let gaze_ptr = node.cast::<EyeGazeSampleTimeEXT>();
                    if !gaze_ptr.is_aligned() {
                        return XrResult::ERROR_VALIDATION_FAILURE;
                    }
                    (*gaze_ptr).time = Time::from_nanos(sample_t.as_ns());
                }
                Ok(None) => {}
                Err(e) => return e,
            }
        }

        XrResult::SUCCESS
    })
}

pub(super) unsafe extern "system" fn xr_destroy_space(space: Space) -> XrResult {
    ffi_guard(|| {
        let entry = match lock_mutex(global_registry()).instance_for_space(space) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let space_raw = space.into_raw();
        {
            let mut core = lock_mutex(&entry.core);
            let Some(removed) = core.spaces.remove(&space_raw) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            if let Some(sess) = core.sessions.get_mut(&removed.session_raw) {
                sess.spaces.retain(|&id| id != space_raw);
            }
        }
        lock_mutex(global_registry()).unregister_space(space_raw);
        XrResult::SUCCESS
    })
}
