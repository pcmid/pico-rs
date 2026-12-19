use std::sync::{Arc, Mutex};

use openxr_sys::{
    GraphicsBindingVulkanKHR, Handle, Instance, Result as XrResult, Session, SessionBeginInfo,
    SessionCreateInfo, SessionState, ViewConfigurationType,
};
use pico_ipc::render::{CreateSessionRequest, DestroySessionRequest, EndSessionRequest};

use crate::abi::{ffi_guard, find_in_next_chain, mut_checked, ref_checked, validate_struct_type};
use crate::state::{SessionStateEntry, global_registry, lock_mutex};
use crate::vulkan::{SessionVulkanContext, SessionVulkanSync, query_physical_device_uuid};

use super::instance_and_system::validate_system_id;

// =============================================================================
// Session 生命周期
// =============================================================================

pub(super) unsafe extern "system" fn xr_create_session(
    instance: Instance,
    create_info: *const SessionCreateInfo,
    session_out: *mut Session,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(out_ref) = mut_checked(session_out) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        *out_ref = Session::NULL;

        let Ok(info) = ref_checked(create_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, SessionCreateInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let (vulkan_ctx, vulkan_device_uuid) = {
            let mut core = lock_mutex(&entry.core);
            if let Err(e) = validate_system_id(&core, info.system_id) {
                return e;
            }
            let vk_binding_node =
                match find_in_next_chain(info.next, GraphicsBindingVulkanKHR::TYPE) {
                    Ok(n) => n,
                    Err(e) => return e,
                };
            if let Some(node) = vk_binding_node {
                if !core.enabled_extensions.khr_vulkan_enable
                    && !core.enabled_extensions.khr_vulkan_enable2
                {
                    return XrResult::ERROR_GRAPHICS_DEVICE_INVALID;
                }
                if !core.vulkan_graphics_requirements_queried {
                    return XrResult::ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING;
                }
                let bind_ptr = node.cast::<GraphicsBindingVulkanKHR>();
                if !bind_ptr.is_aligned() {
                    return XrResult::ERROR_VALIDATION_FAILURE;
                }
                let binding = &*bind_ptr;
                let gipa = core.resolve_vk_gipa();
                let ctx = match SessionVulkanContext::from_binding(binding, gipa) {
                    Ok(c) => c,
                    Err(e) => return e,
                };
                let uuid = if let Some(gipa_fn) = gipa {
                    query_physical_device_uuid(gipa_fn, binding.instance, binding.physical_device)
                } else {
                    let mut fallback = [0u8; 16];
                    fallback[..8]
                        .copy_from_slice(&(binding.physical_device as usize as u64).to_le_bytes());
                    fallback
                };
                (Some(ctx), uuid)
            } else if core.enabled_extensions.mnd_headless {
                (None, [0u8; 16])
            } else {
                return XrResult::ERROR_GRAPHICS_DEVICE_INVALID;
            }
        };

        let (server_ok, _fds) = match entry.ipc.with_client(false, |ipc| {
            ipc.call(&CreateSessionRequest { vulkan_device_uuid }, &[])
        }) {
            Ok(v) => v,
            Err(err) => return err,
        };

        let session_raw = {
            let mut reg = lock_mutex(global_registry());
            let raw = reg.alloc_raw_handle();
            reg.register_session(raw, instance.into_raw());
            raw
        };
        let session_handle = Session::from_raw(session_raw);

        let vulkan_sync = vulkan_ctx
            .as_ref()
            .and_then(|ctx| SessionVulkanSync::try_init(ctx))
            .map(|s| Arc::new(Mutex::new(s)));

        {
            let mut core = lock_mutex(&entry.core);
            core.sessions.insert(
                session_raw,
                SessionStateEntry {
                    server_session_id: server_ok.session_id,
                    state: SessionState::READY,
                    running: false,
                    exit_requested: false,
                    wait_frame_in_flight: false,
                    pending_waited_frames: 0,
                    frame_begun: false,
                    next_frame_wake_ns: None,
                    located_pose_history: std::collections::VecDeque::with_capacity(
                        crate::state::LOCATED_POSE_RING_CAPACITY,
                    ),
                    vulkan_ctx,
                    vulkan_sync,
                    input: Default::default(),
                    spaces: Vec::new(),
                    swapchains: Vec::new(),
                    hand_trackers: Vec::new(),
                },
            );
            core.push_session_state(session_handle, SessionState::IDLE);
            core.push_session_state(session_handle, SessionState::READY);
        }

        *out_ref = session_handle;
        XrResult::SUCCESS
    })
}

pub(super) unsafe extern "system" fn xr_destroy_session(session: Session) -> XrResult {
    ffi_guard(|| {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let session_raw = session.into_raw();

        let (
            server_session_id,
            spaces,
            swapchains,
            hand_trackers,
            _deferred_swapchains,
            _deferred_sync,
        ) = {
            let mut core = lock_mutex(&entry.core);
            let Some(mut sess) = core.sessions.remove(&session_raw) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            let mut removed_swapchains = Vec::with_capacity(sess.swapchains.len());
            for sc in &sess.swapchains {
                if let Some(removed_sc) = core.swapchains.remove(sc) {
                    removed_swapchains.push(removed_sc);
                }
            }
            for sp in &sess.spaces {
                core.spaces.remove(sp);
            }
            for ht in &sess.hand_trackers {
                core.hand_trackers.remove(ht);
            }
            let vk_sync = sess.vulkan_sync.take();
            (
                sess.server_session_id,
                sess.spaces,
                sess.swapchains,
                sess.hand_trackers,
                removed_swapchains,
                vk_sync,
            )
        };

        {
            let mut reg = lock_mutex(global_registry());
            reg.unregister_session(session_raw);
            for sp in spaces {
                reg.unregister_space(sp);
            }
            for sc in swapchains {
                reg.unregister_swapchain(sc);
            }
            for ht in hand_trackers {
                reg.unregister_hand_tracker(ht);
            }
        }

        match entry.ipc.with_client(true, |ipc| {
            ipc.call(
                &DestroySessionRequest {
                    session_id: server_session_id,
                },
                &[],
            )
        }) {
            Ok(_) => XrResult::SUCCESS,
            Err(err) => err,
        }
    })
}

pub(super) unsafe extern "system" fn xr_begin_session(
    session: Session,
    begin_info: *const SessionBeginInfo,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(begin_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, SessionBeginInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if info.primary_view_configuration_type != ViewConfigurationType::PRIMARY_STEREO {
            return XrResult::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
        }

        let mut core = lock_mutex(&entry.core);
        let Some(sess) = core.sessions.get_mut(&session.into_raw()) else {
            return XrResult::ERROR_HANDLE_INVALID;
        };
        if sess.running {
            return XrResult::ERROR_SESSION_RUNNING;
        }
        if sess.state != SessionState::READY {
            return XrResult::ERROR_SESSION_NOT_READY;
        }
        sess.running = true;
        sess.exit_requested = false;
        sess.wait_frame_in_flight = false;
        sess.pending_waited_frames = 0;
        sess.frame_begun = false;
        sess.next_frame_wake_ns = None;
        sess.located_pose_history.clear();
        sess.state = SessionState::FOCUSED;
        core.push_session_state(session, SessionState::SYNCHRONIZED);
        core.push_session_state(session, SessionState::VISIBLE);
        core.push_session_state(session, SessionState::FOCUSED);
        XrResult::SUCCESS
    })
}

pub(super) unsafe extern "system" fn xr_request_exit_session(session: Session) -> XrResult {
    ffi_guard(|| {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let mut core = lock_mutex(&entry.core);
        let Some(sess) = core.sessions.get_mut(&session.into_raw()) else {
            return XrResult::ERROR_HANDLE_INVALID;
        };
        if !sess.running {
            return XrResult::ERROR_SESSION_NOT_RUNNING;
        }
        sess.exit_requested = true;
        sess.state = SessionState::STOPPING;
        core.push_session_state(session, SessionState::VISIBLE);
        core.push_session_state(session, SessionState::SYNCHRONIZED);
        core.push_session_state(session, SessionState::STOPPING);
        XrResult::SUCCESS
    })
}

pub(super) unsafe extern "system" fn xr_end_session(session: Session) -> XrResult {
    ffi_guard(|| {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let server_session_id = {
            let mut core = lock_mutex(&entry.core);
            let Some(sess) = core.sessions.get_mut(&session.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            if !sess.running {
                return XrResult::ERROR_SESSION_NOT_RUNNING;
            }
            if sess.state != SessionState::STOPPING {
                return XrResult::ERROR_SESSION_NOT_STOPPING;
            }
            let exit_requested = sess.exit_requested;
            let server_sid = sess.server_session_id;
            sess.running = false;
            sess.exit_requested = false;
            sess.wait_frame_in_flight = false;
            sess.pending_waited_frames = 0;
            sess.frame_begun = false;
            sess.next_frame_wake_ns = None;
            sess.located_pose_history.clear();
            let target_state = if exit_requested {
                SessionState::EXITING
            } else {
                SessionState::READY
            };
            sess.state = target_state;
            core.push_session_state(session, SessionState::IDLE);
            core.push_session_state(session, target_state);
            server_sid
        };

        match entry.ipc.with_client(true, |ipc| {
            ipc.call(
                &EndSessionRequest {
                    session_id: server_session_id,
                },
                &[],
            )
        }) {
            Ok(_) => XrResult::SUCCESS,
            Err(err) => err,
        }
    })
}
