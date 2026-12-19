use std::os::unix::io::AsFd;
use std::ptr;

use openxr_sys::{
    CompositionLayerProjection, CompositionLayerProjectionView, Duration, EnvironmentBlendMode,
    FrameBeginInfo, FrameEndInfo, FrameState, FrameWaitInfo, Handle, Result as XrResult, Session,
    Time, View, ViewConfigurationType, ViewLocateInfo, ViewState,
};
use pico_ipc::render::{
    BeginFrameRequest, EndFrameRequest, FrameSyncDesc, ProjectionLayerDesc, ProjectionViewDesc,
    RenderHeadPoseDesc, SwapchainSubImageRect, WaitFrameRequest,
};
use pico_ipc::shm::Posef;
use pico_ipc::time::MonotonicNs;

use crate::abi::{
    ffi_guard, mut_checked, mut_slice_checked, opt_ref_checked, ref_checked, slice_checked,
    validate_struct_type,
};
use crate::state::{global_registry, lock_mutex};
use crate::tracking::{
    POSE_FLAGS_TRACKED, ResolvedSpaceState, build_stereo_views_with_optics, compute_relative_space,
    normalize_quat, reconstruct_world_head_pose_from_views, resolve_motion_pose,
    resolve_stereo_eye_offsets, vec3_is_finite, xr_pose_is_valid, xr_pose_to_shm,
};

use super::MAX_COMPOSITION_LAYERS;
use super::space::{resolve_session_pose_snapshot, resolve_space_in_world};

// =============================================================================
// Frame 循环与立体视图定位
// =============================================================================

/// 在不持有任何互斥锁的前提下，使用 `CLOCK_MONOTONIC` 绝对时间精确休眠至下一显示周期唤醒点。
fn sleep_until_monotonic(target: MonotonicNs) {
    let raw_ns = target.as_ns();
    if raw_ns <= 0 || MonotonicNs::now().as_ns() >= raw_ns {
        return;
    }
    let ts = libc::timespec {
        tv_sec: (raw_ns / 1_000_000_000) as libc::time_t,
        tv_nsec: (raw_ns % 1_000_000_000) as libc::c_long,
    };
    loop {
        // SAFETY: `CLOCK_MONOTONIC` + `TIMER_ABSTIME` 使用合法只读 `timespec`；信号中断时按原绝对时刻重试零漂移。
        let rc = unsafe {
            libc::clock_nanosleep(
                libc::CLOCK_MONOTONIC,
                libc::TIMER_ABSTIME,
                &raw const ts,
                ptr::null_mut(),
            )
        };
        if rc != libc::EINTR || MonotonicNs::now().as_ns() >= raw_ns {
            break;
        }
    }
}

/// 按物理刷新周期计算下一帧 `xrWaitFrame` 的单调唤醒时刻（无累积漂移；超时后重锚定 `now + period`）。
pub(crate) fn advance_frame_wake_deadline(
    prev_target: Option<MonotonicNs>,
    now: MonotonicNs,
    display_period_ns: i64,
) -> MonotonicNs {
    let period = display_period_ns.clamp(1_000_000, 100_000_000);
    match prev_target {
        Some(prev) => {
            let candidate = prev.saturating_add_ns(period);
            if candidate.as_ns() <= now.as_ns() {
                now.saturating_add_ns(period)
            } else {
                candidate
            }
        }
        None => now.saturating_add_ns(period),
    }
}

pub(super) unsafe extern "system" fn xr_wait_frame(
    session: Session,
    frame_wait_info: *const FrameWaitInfo,
    frame_state: *mut FrameState,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        match opt_ref_checked(frame_wait_info) {
            Ok(Some(info)) => {
                if validate_struct_type(info.ty, FrameWaitInfo::TYPE).is_err() {
                    return XrResult::ERROR_VALIDATION_FAILURE;
                }
            }
            Ok(None) => {}
            Err(e) => return e,
        }
        let Ok(out_state) = mut_checked(frame_state) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(out_state.ty, FrameState::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let (server_session_id, wake_target) = {
            let mut core = lock_mutex(&entry.core);
            let Some(sess) = core.sessions.get_mut(&session.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            if !sess.running {
                return XrResult::ERROR_SESSION_NOT_RUNNING;
            }
            if sess.wait_frame_in_flight || sess.pending_waited_frames >= 1 {
                return XrResult::ERROR_CALL_ORDER_INVALID;
            }
            sess.wait_frame_in_flight = true;
            (sess.server_session_id, sess.next_frame_wake_ns)
        };

        // 在彻底释放 `entry.core` 且未占用任何 IPC 连接的前提下按显示周期节流休眠。
        if let Some(target) = wake_target {
            sleep_until_monotonic(target);
        }

        let (ok, _) = match entry.ipc.with_client(true, |ipc| {
            ipc.call(
                &WaitFrameRequest {
                    session_id: server_session_id,
                },
                &[],
            )
        }) {
            Ok(v) => v,
            Err(err) => {
                if let Some(sess) = lock_mutex(&entry.core)
                    .sessions
                    .get_mut(&session.into_raw())
                {
                    sess.wait_frame_in_flight = false;
                }
                return err;
            }
        };

        let now = MonotonicNs::now();
        let wait_pose_snapshot = entry.shm.read_latest_pose();
        {
            let mut core = lock_mutex(&entry.core);
            let Some(sess) = core.sessions.get_mut(&session.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            sess.wait_frame_in_flight = false;
            if !sess.running {
                return XrResult::ERROR_SESSION_NOT_RUNNING;
            }
            sess.next_frame_wake_ns = Some(advance_frame_wake_deadline(
                sess.next_frame_wake_ns,
                now,
                ok.predicted_display_period_ns,
            ));
            sess.pending_waited_frames = sess.pending_waited_frames.saturating_add(1).min(1);
            if let Some(f) = wait_pose_snapshot
                && (f.hmd.flags & POSE_FLAGS_TRACKED) == POSE_FLAGS_TRACKED
            {
                sess.record_located_pose(ok.predicted_display_time, f);
            }
        }

        // 严格同源 `MonotonicNs`：直接透传服务端返回的 `CLOCK_MONOTONIC` 预测显示时间，零跨时钟源换算偏差。
        out_state.predicted_display_time = Time::from_nanos(ok.predicted_display_time.as_ns());
        out_state.predicted_display_period = Duration::from_nanos(ok.predicted_display_period_ns);
        out_state.should_render = openxr_sys::Bool32::from_raw(u32::from(ok.should_render));
        XrResult::SUCCESS
    })
}

pub(super) unsafe extern "system" fn xr_begin_frame(
    session: Session,
    frame_begin_info: *const FrameBeginInfo,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        match opt_ref_checked(frame_begin_info) {
            Ok(Some(info)) => {
                if validate_struct_type(info.ty, FrameBeginInfo::TYPE).is_err() {
                    return XrResult::ERROR_VALIDATION_FAILURE;
                }
            }
            Ok(None) => {}
            Err(e) => return e,
        }

        let (server_session_id, was_begun) = {
            let core = lock_mutex(&entry.core);
            let Some(sess) = core.sessions.get(&session.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            if !sess.running {
                return XrResult::ERROR_SESSION_NOT_RUNNING;
            }
            if sess.pending_waited_frames == 0 {
                return XrResult::ERROR_CALL_ORDER_INVALID;
            }
            (sess.server_session_id, sess.frame_begun)
        };

        let (ok, _) = match entry.ipc.with_client(true, |ipc| {
            ipc.call(
                &BeginFrameRequest {
                    session_id: server_session_id,
                },
                &[],
            )
        }) {
            Ok(v) => v,
            Err(err) => return err,
        };

        let local_discarded = if let Some(sess) = lock_mutex(&entry.core)
            .sessions
            .get_mut(&session.into_raw())
        {
            let prev_begun = sess.frame_begun;
            sess.pending_waited_frames = sess.pending_waited_frames.saturating_sub(1);
            sess.frame_begun = true;
            prev_begun
        } else {
            was_begun
        };

        if ok.frame_discarded || local_discarded {
            XrResult::FRAME_DISCARDED
        } else {
            XrResult::SUCCESS
        }
    })
}

pub(super) unsafe extern "system" fn xr_end_frame(
    session: Session,
    frame_end_info: *const FrameEndInfo,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(frame_end_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, FrameEndInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if info.display_time.as_nanos() <= 0 {
            return XrResult::ERROR_TIME_INVALID;
        }
        if info.environment_blend_mode != EnvironmentBlendMode::OPAQUE {
            return XrResult::ERROR_ENVIRONMENT_BLEND_MODE_UNSUPPORTED;
        }
        if info.layer_count > MAX_COMPOSITION_LAYERS {
            return XrResult::ERROR_LAYER_LIMIT_EXCEEDED;
        }
        if info.layer_count > 0 && info.layers.is_null() {
            return XrResult::ERROR_LAYER_INVALID;
        }

        let target_time = MonotonicNs::from_raw_ns(info.display_time.as_nanos());
        let latest_shm_pose = entry.shm.read_latest_pose();
        let optical = entry.shm.read_optical_config();
        let (left_eye_offset, right_eye_offset) = resolve_stereo_eye_offsets(optical.as_ref());

        let (server_session_id, encoded_layers, sync_fd) = {
            let core = lock_mutex(&entry.core);
            let Some(sess) = core.sessions.get(&session.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            if !sess.running {
                return XrResult::ERROR_SESSION_NOT_RUNNING;
            }
            if !sess.frame_begun {
                return XrResult::ERROR_CALL_ORDER_INVALID;
            }
            let matched_pose_frame = sess
                .find_located_pose(target_time)
                .copied()
                .or(latest_shm_pose);

            let layer_ptrs = match slice_checked(info.layers, info.layer_count) {
                Ok(s) => s,
                Err(_) => return XrResult::ERROR_LAYER_INVALID,
            };

            let mut layers_out = Vec::with_capacity(layer_ptrs.len());
            for &layer_ptr in layer_ptrs {
                if layer_ptr.is_null() || !layer_ptr.is_aligned() {
                    return XrResult::ERROR_LAYER_INVALID;
                }
                let base = &*layer_ptr;
                if base.ty != CompositionLayerProjection::TYPE {
                    return XrResult::ERROR_LAYER_INVALID;
                }
                let proj_ptr = layer_ptr.cast::<CompositionLayerProjection>();
                if !proj_ptr.is_aligned() {
                    return XrResult::ERROR_LAYER_INVALID;
                }
                let proj = &*proj_ptr;

                let Some(sp) = core.spaces.get(&proj.space.into_raw()) else {
                    return XrResult::ERROR_HANDLE_INVALID;
                };
                if sp.session_raw != session.into_raw() {
                    return XrResult::ERROR_HANDLE_INVALID;
                }
                if proj.view_count == 0 || proj.views.is_null() {
                    return XrResult::ERROR_VALIDATION_FAILURE;
                }
                let views_slice = match slice_checked(proj.views, proj.view_count) {
                    Ok(s) => s,
                    Err(e) => return e,
                };

                let mut views_out = Vec::with_capacity(views_slice.len());
                let mut view_poses_in_proj = Vec::with_capacity(views_slice.len().min(2));
                for v in views_slice {
                    if validate_struct_type(v.ty, CompositionLayerProjectionView::TYPE).is_err() {
                        return XrResult::ERROR_VALIDATION_FAILURE;
                    }
                    if !xr_pose_is_valid(v.pose) {
                        return XrResult::ERROR_POSE_INVALID;
                    }
                    if !v.fov.angle_left.is_finite()
                        || !v.fov.angle_right.is_finite()
                        || !v.fov.angle_up.is_finite()
                        || !v.fov.angle_down.is_finite()
                        || v.fov.angle_left >= v.fov.angle_right
                        || v.fov.angle_down >= v.fov.angle_up
                    {
                        return XrResult::ERROR_VALIDATION_FAILURE;
                    }

                    let Some(sc) = core.swapchains.get(&v.sub_image.swapchain.into_raw()) else {
                        return XrResult::ERROR_HANDLE_INVALID;
                    };
                    if sc.session_raw != session.into_raw() {
                        return XrResult::ERROR_HANDLE_INVALID;
                    }
                    if v.sub_image.image_array_index >= sc.array_size {
                        return XrResult::ERROR_VALIDATION_FAILURE;
                    }
                    let rect = v.sub_image.image_rect;
                    if rect.offset.x < 0
                        || rect.offset.y < 0
                        || rect.extent.width <= 0
                        || rect.extent.height <= 0
                    {
                        return XrResult::ERROR_SWAPCHAIN_RECT_INVALID;
                    }
                    let end_x = i64::from(rect.offset.x) + i64::from(rect.extent.width);
                    let end_y = i64::from(rect.offset.y) + i64::from(rect.extent.height);
                    if end_x > i64::from(sc.width) || end_y > i64::from(sc.height) {
                        return XrResult::ERROR_SWAPCHAIN_RECT_INVALID;
                    }

                    if view_poses_in_proj.len() < 2 {
                        view_poses_in_proj.push(xr_pose_to_shm(v.pose));
                    }
                    views_out.push(ProjectionViewDesc {
                        sub_image: SwapchainSubImageRect {
                            swapchain_id: sc.server_id,
                            array_index: v.sub_image.image_array_index,
                            x: rect.offset.x,
                            y: rect.offset.y,
                            width: rect.extent.width as u32,
                            height: rect.extent.height as u32,
                        },
                        orientation_xyzw: [
                            v.pose.orientation.x,
                            v.pose.orientation.y,
                            v.pose.orientation.z,
                            v.pose.orientation.w,
                        ],
                        position_xyz: [v.pose.position.x, v.pose.position.y, v.pose.position.z],
                        fov_radians: [
                            v.fov.angle_left,
                            v.fov.angle_right,
                            v.fov.angle_up,
                            v.fov.angle_down,
                        ],
                    });
                }

                let locked_tracked_head_pose = matched_pose_frame.as_ref().and_then(|pf| {
                    if (pf.hmd.flags & POSE_FLAGS_TRACKED) == POSE_FLAGS_TRACKED
                        && vec3_is_finite(pf.hmd.pose.position)
                        && let Some(norm_ori) = normalize_quat(pf.hmd.pose.orientation)
                    {
                        Some(Posef {
                            orientation: norm_ori,
                            position: pf.hmd.pose.position,
                        })
                    } else {
                        None
                    }
                });
                let world_head = if let Some(locked_head) = locked_tracked_head_pose {
                    // 按官方双端契约（picostreaming-openxr.dll MergeAndSubmit 0x1800762c0）：
                    // 直接采用 xrWaitFrame 锁定的物理 HMD 中心位姿写入 60B 包头，忽略应用层在 ProjectionView.pose 中改写的偏移或符号翻转。
                    locked_head
                } else {
                    let (proj_space_world, _) = resolve_space_in_world(
                        &core,
                        *sp,
                        matched_pose_frame.as_ref(),
                        optical.as_ref(),
                        target_time,
                    );
                    let space_world_pose = proj_space_world
                        .location_flags
                        .contains(
                            openxr_sys::SpaceLocationFlags::ORIENTATION_VALID
                                | openxr_sys::SpaceLocationFlags::POSITION_VALID,
                        )
                        .then_some(proj_space_world.pose);
                    reconstruct_world_head_pose_from_views(
                        space_world_pose,
                        &view_poses_in_proj,
                        left_eye_offset,
                        right_eye_offset,
                    )
                };
                let render_head_pose = Some(RenderHeadPoseDesc {
                    orientation_xyzw: [
                        world_head.orientation.x,
                        world_head.orientation.y,
                        world_head.orientation.z,
                        world_head.orientation.w,
                    ],
                    position_xyz: [
                        world_head.position.x,
                        world_head.position.y,
                        world_head.position.z,
                    ],
                    hmd_timestamp_ns: matched_pose_frame
                        .as_ref()
                        .map_or(0, |f| f.headset_timestamp_ns),
                    host_sample_time_ns: matched_pose_frame
                        .as_ref()
                        .map_or(0, |f| f.sample_time.as_ns()),
                });

                layers_out.push(ProjectionLayerDesc {
                    views: views_out,
                    render_head_pose,
                });
            }

            let server_sid = sess.server_session_id;
            let vk_sync_arc = if !layers_out.is_empty() {
                sess.vulkan_sync.clone()
            } else {
                None
            };
            (server_sid, layers_out, vk_sync_arc)
        };

        // 在 `entry.core` 锁外按进程级 `VkQueue` 锁串行导出 `SYNC_FD`，避免阻塞 `xrWaitFrame` 或其他会话状态查询。
        let sync_fd = if let Some(vk_sync) = sync_fd {
            match lock_mutex(&vk_sync).export_end_frame_sync_fd() {
                Ok(fd) => fd,
                Err(e) => return e,
            }
        } else {
            None
        };

        let sync = FrameSyncDesc {
            timeline_semaphore_value: None,
            has_acquire_fence_fd: sync_fd.is_some(),
        };
        let req = EndFrameRequest {
            session_id: server_session_id,
            display_time: MonotonicNs::from_raw_ns(info.display_time.as_nanos()),
            layers: encoded_layers,
            sync,
        };

        let rpc_res = entry.ipc.with_client(true, |ipc| {
            if let Some(ref fd) = sync_fd {
                ipc.call(&req, &[fd.as_fd()])
            } else {
                ipc.call(&req, &[])
            }
        });
        drop(sync_fd);

        match rpc_res {
            Ok(_) => {
                if let Some(sess) = lock_mutex(&entry.core)
                    .sessions
                    .get_mut(&session.into_raw())
                {
                    sess.frame_begun = false;
                }
                XrResult::SUCCESS
            }
            Err(err) => err,
        }
    })
}

pub(super) unsafe extern "system" fn xr_locate_views(
    session: Session,
    view_locate_info: *const ViewLocateInfo,
    view_state: *mut ViewState,
    view_capacity_input: u32,
    view_count_output: *mut u32,
    views: *mut View,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(view_locate_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, ViewLocateInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if info.view_configuration_type != ViewConfigurationType::PRIMARY_STEREO {
            return XrResult::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
        }
        if info.display_time.as_nanos() <= 0 {
            return XrResult::ERROR_TIME_INVALID;
        }
        let Ok(state_out) = mut_checked(view_state) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(state_out.ty, ViewState::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let Ok(count_out) = mut_checked(view_count_output) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };

        let target_time = MonotonicNs::from_raw_ns(info.display_time.as_nanos());
        let latest_frame = entry.shm.read_latest_pose();
        let optical = entry.shm.read_optical_config();

        let hmd_in_base = {
            let mut core = lock_mutex(&entry.core);
            let Some(&base_st) = core.spaces.get(&info.space.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            if base_st.session_raw != session.into_raw() {
                return XrResult::ERROR_HANDLE_INVALID;
            }
            let frame = {
                let sess_opt = core.sessions.get_mut(&session.into_raw());
                match resolve_session_pose_snapshot(sess_opt, target_time, latest_frame) {
                    Some(f) => {
                        if let Some(sess) = core.sessions.get_mut(&session.into_raw())
                            && sess.find_located_pose(target_time).is_none()
                        {
                            sess.record_located_pose(target_time, f);
                        }
                        Some(f)
                    }
                    None => None,
                }
            };
            let hmd_world = match frame.as_ref() {
                Some(f) => resolve_motion_pose(&f.hmd),
                None => ResolvedSpaceState::untracked(),
            };
            let (base_world, _) = resolve_space_in_world(
                &core,
                base_st,
                frame.as_ref(),
                optical.as_ref(),
                target_time,
            );
            compute_relative_space(hmd_world, base_world)
        };

        let (flags, stereo_views) = build_stereo_views_with_optics(hmd_in_base, optical.as_ref());
        state_out.view_state_flags = flags;
        *count_out = 2;

        if view_capacity_input == 0 {
            return XrResult::SUCCESS;
        }
        if view_capacity_input < 2 {
            return XrResult::ERROR_SIZE_INSUFFICIENT;
        }
        let Ok(out_views) = mut_slice_checked(views, view_capacity_input) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        for (dst, src) in out_views.iter_mut().take(2).zip(stereo_views.iter()) {
            if validate_struct_type(dst.ty, View::TYPE).is_err() {
                return XrResult::ERROR_VALIDATION_FAILURE;
            }
            dst.pose = src.pose;
            dst.fov = src.fov;
        }

        XrResult::SUCCESS
    })
}
