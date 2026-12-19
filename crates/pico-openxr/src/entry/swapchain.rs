use openxr_sys::{
    Handle, Result as XrResult, Session, Swapchain, SwapchainCreateInfo, SwapchainImageAcquireInfo,
    SwapchainImageBaseHeader, SwapchainImageReleaseInfo, SwapchainImageVulkanKHR,
    SwapchainImageWaitInfo,
};
use pico_ipc::render::{
    AcquireSwapchainImageRequest, CreateSwapchainRequest, DestroySwapchainRequest,
    ReleaseSwapchainImageRequest, WaitSwapchainImageRequest,
};

use crate::abi::{
    ffi_guard, fill_two_call_slice, mut_checked, mut_slice_checked, opt_ref_checked, ref_checked,
    validate_struct_type,
};
use crate::state::{
    InstanceEntry, SUPPORTED_SWAPCHAIN_FORMATS, SwapchainState, alloc_raw_handle, global_registry,
    lock_mutex,
};
use crate::tracking::{MAX_EYE_HEIGHT, MAX_EYE_WIDTH};
use crate::vulkan::import_server_swapchain_backing;

// =============================================================================
// Swapchain 管理（服务端单向 FD 导入 + 四态槽位协同）
// =============================================================================

pub(super) unsafe extern "system" fn xr_enumerate_swapchain_formats(
    session: Session,
    format_capacity_input: u32,
    format_count_output: *mut u32,
    formats: *mut i64,
) -> XrResult {
    ffi_guard(|| unsafe {
        if lock_mutex(global_registry())
            .instance_for_session(session)
            .is_err()
        {
            return XrResult::ERROR_HANDLE_INVALID;
        }
        fill_two_call_slice(
            SUPPORTED_SWAPCHAIN_FORMATS,
            format_capacity_input,
            format_count_output,
            formats,
        )
    })
}

pub(super) unsafe extern "system" fn xr_create_swapchain(
    session: Session,
    create_info: *const SwapchainCreateInfo,
    swapchain_out: *mut Swapchain,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_session(session) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(out_ref) = mut_checked(swapchain_out) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        *out_ref = Swapchain::NULL;

        let Ok(info) = ref_checked(create_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, SwapchainCreateInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if info.width == 0
            || info.height == 0
            || info.width > MAX_EYE_WIDTH
            || info.height > MAX_EYE_HEIGHT
            || info.array_size == 0
            || info.sample_count == 0
            || info.mip_count == 0
            || (info.face_count != 1 && info.face_count != 6)
        {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        if !SUPPORTED_SWAPCHAIN_FORMATS.contains(&info.format) {
            return XrResult::ERROR_SWAPCHAIN_FORMAT_UNSUPPORTED;
        }

        let (inst_raw, server_session_id, vk_ctx) = {
            let core = lock_mutex(&entry.core);
            let Some(sess) = core.sessions.get(&session.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            (
                core.handle.into_raw(),
                sess.server_session_id,
                sess.vulkan_ctx,
            )
        };

        let req = CreateSwapchainRequest {
            session_id: server_session_id,
            width: info.width,
            height: info.height,
            format: info.format as u32,
            array_size: info.array_size,
            sample_count: info.sample_count,
            usage_flags: info.usage_flags.into_raw(),
        };

        let (ok, fds) = match entry.ipc.with_client(true, |ipc| ipc.call(&req, &[])) {
            Ok(v) => v,
            Err(err) => return err,
        };

        let imported = match import_server_swapchain_backing(
            &ok.backing,
            fds,
            info.array_size,
            info.sample_count,
            info.usage_flags.into_raw(),
            vk_ctx.as_ref(),
        ) {
            Ok(b) => b,
            Err(e) => {
                // 导入失败时通知服务端回收其刚刚分配的 Swapchain 资源，同时所有 FD 已在上面安全关闭。
                let _ = entry.ipc.with_client(true, |ipc| {
                    ipc.call(
                        &DestroySwapchainRequest {
                            session_id: server_session_id,
                            swapchain_id: ok.swapchain_id,
                        },
                        &[],
                    )
                });
                return e;
            }
        };

        let sc_raw = alloc_raw_handle();
        let handle = Swapchain::from_raw(sc_raw);

        {
            let mut core = lock_mutex(&entry.core);
            let Some(sess) = core.sessions.get_mut(&session.into_raw()) else {
                drop(imported);
                return XrResult::ERROR_HANDLE_INVALID;
            };
            sess.swapchains.push(sc_raw);
            core.swapchains.insert(
                sc_raw,
                SwapchainState {
                    server_id: ok.swapchain_id,
                    session_raw: session.into_raw(),
                    width: info.width,
                    height: info.height,
                    array_size: info.array_size,
                    backing: imported,
                },
            );
        }
        lock_mutex(global_registry()).register_swapchain(sc_raw, inst_raw);

        *out_ref = handle;
        XrResult::SUCCESS
    })
}

pub(super) unsafe extern "system" fn xr_destroy_swapchain(swapchain: Swapchain) -> XrResult {
    ffi_guard(|| {
        let entry = match lock_mutex(global_registry()).instance_for_swapchain(swapchain) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let sc_raw = swapchain.into_raw();

        let (server_session_id, server_swapchain_id, _deferred_removed) = {
            let mut core = lock_mutex(&entry.core);
            let Some(removed) = core.swapchains.remove(&sc_raw) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            let server_session_id = core
                .sessions
                .get_mut(&removed.session_raw)
                .map(|sess| {
                    sess.swapchains.retain(|&id| id != sc_raw);
                    sess.server_session_id
                })
                .unwrap_or(0);
            let server_id = removed.server_id;
            (server_session_id, server_id, removed)
        };

        lock_mutex(global_registry()).unregister_swapchain(sc_raw);

        match entry.ipc.with_client(true, |ipc| {
            ipc.call(
                &DestroySwapchainRequest {
                    session_id: server_session_id,
                    swapchain_id: server_swapchain_id,
                },
                &[],
            )
        }) {
            Ok(_) => XrResult::SUCCESS,
            Err(err) => err,
        }
    })
}

pub(super) unsafe extern "system" fn xr_enumerate_swapchain_images(
    swapchain: Swapchain,
    image_capacity_input: u32,
    image_count_output: *mut u32,
    images: *mut SwapchainImageBaseHeader,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_swapchain(swapchain) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let handles = {
            let core = lock_mutex(&entry.core);
            let Some(sc) = core.swapchains.get(&swapchain.into_raw()) else {
                return XrResult::ERROR_HANDLE_INVALID;
            };
            sc.backing.image_handles()
        };

        let Ok(count_out) = mut_checked(image_count_output) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        let needed = handles.len() as u32;
        *count_out = needed;
        if image_capacity_input == 0 {
            return XrResult::SUCCESS;
        }
        if image_capacity_input < needed {
            return XrResult::ERROR_SIZE_INSUFFICIENT;
        }
        if images.is_null() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let vk_images_ptr = images.cast::<SwapchainImageVulkanKHR>();
        let Ok(vk_images) = mut_slice_checked(vk_images_ptr, image_capacity_input) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        for (dst, &vk_handle) in vk_images.iter_mut().zip(handles.iter()) {
            if validate_struct_type(dst.ty, SwapchainImageVulkanKHR::TYPE).is_err() {
                return XrResult::ERROR_VALIDATION_FAILURE;
            }
            dst.image = vk_handle;
        }
        XrResult::SUCCESS
    })
}

fn lookup_swapchain_server_ids(
    entry: &InstanceEntry,
    swapchain: Swapchain,
) -> Result<(u64, u64), XrResult> {
    let core = lock_mutex(&entry.core);
    let sc = core
        .swapchains
        .get(&swapchain.into_raw())
        .ok_or(XrResult::ERROR_HANDLE_INVALID)?;
    let sess = core
        .sessions
        .get(&sc.session_raw)
        .ok_or(XrResult::ERROR_HANDLE_INVALID)?;
    Ok((sess.server_session_id, sc.server_id))
}

pub(super) unsafe extern "system" fn xr_acquire_swapchain_image(
    swapchain: Swapchain,
    acquire_info: *const SwapchainImageAcquireInfo,
    index: *mut u32,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_swapchain(swapchain) {
            Ok(e) => e,
            Err(e) => return e,
        };
        match opt_ref_checked(acquire_info) {
            Ok(Some(info)) => {
                if validate_struct_type(info.ty, SwapchainImageAcquireInfo::TYPE).is_err() {
                    return XrResult::ERROR_VALIDATION_FAILURE;
                }
            }
            Ok(None) => {}
            Err(e) => return e,
        }
        let Ok(idx_out) = mut_checked(index) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        let (server_session_id, server_swapchain_id) =
            match lookup_swapchain_server_ids(&entry, swapchain) {
                Ok(v) => v,
                Err(e) => return e,
            };

        match entry.ipc.with_client(true, |ipc| {
            ipc.call(
                &AcquireSwapchainImageRequest {
                    session_id: server_session_id,
                    swapchain_id: server_swapchain_id,
                },
                &[],
            )
        }) {
            Ok((ok, _)) => {
                *idx_out = ok.slot_index;
                XrResult::SUCCESS
            }
            Err(err) => err,
        }
    })
}

/// 计算 `xrWaitSwapchainImage` 对应的 IPC 客户端读取超时：
/// - `timeout_ns <= 0`：服务端立即返回，客户端采用 10s 默认读写保护超时；
/// - `timeout_ns == i64::MAX`（`XR_INFINITE_DURATION`）：不设客户端 `SO_RCVTIMEO` 截断（服务端进程退出仍由内核立即返回 EOF）；
/// - `0 < timeout_ns < i64::MAX`：在应用传入超时基础上附加 5s 余量（下限 10s，不设 60s 硬截断），确保始终由服务端先到期并返回 `WaitSwapchainImageOk { timed_out: true }`。
pub(crate) fn wait_swapchain_ipc_read_timeout(timeout_ns: i64) -> Option<std::time::Duration> {
    if timeout_ns <= 0 {
        Some(std::time::Duration::from_secs(10))
    } else if timeout_ns == i64::MAX {
        None
    } else {
        std::time::Duration::from_nanos(timeout_ns as u64)
            .checked_add(std::time::Duration::from_secs(5))
            .map(|d| d.max(std::time::Duration::from_secs(10)))
    }
}

pub(super) unsafe extern "system" fn xr_wait_swapchain_image(
    swapchain: Swapchain,
    wait_info: *const SwapchainImageWaitInfo,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_swapchain(swapchain) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(wait_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, SwapchainImageWaitInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let (server_session_id, server_swapchain_id) =
            match lookup_swapchain_server_ids(&entry, swapchain) {
                Ok(v) => v,
                Err(e) => return e,
            };

        let timeout_ns = info.timeout.as_nanos();
        let read_timeout = wait_swapchain_ipc_read_timeout(timeout_ns);

        match entry.ipc.with_client(true, |ipc| {
            ipc.call_with_read_timeout(
                &WaitSwapchainImageRequest {
                    session_id: server_session_id,
                    swapchain_id: server_swapchain_id,
                    timeout_ns,
                },
                &[],
                read_timeout,
            )
        }) {
            Ok((ok, _)) => {
                if ok.timed_out {
                    XrResult::TIMEOUT_EXPIRED
                } else {
                    XrResult::SUCCESS
                }
            }
            Err(err) => err,
        }
    })
}

pub(super) unsafe extern "system" fn xr_release_swapchain_image(
    swapchain: Swapchain,
    release_info: *const SwapchainImageReleaseInfo,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).instance_for_swapchain(swapchain) {
            Ok(e) => e,
            Err(e) => return e,
        };
        match opt_ref_checked(release_info) {
            Ok(Some(info)) => {
                if validate_struct_type(info.ty, SwapchainImageReleaseInfo::TYPE).is_err() {
                    return XrResult::ERROR_VALIDATION_FAILURE;
                }
            }
            Ok(None) => {}
            Err(e) => return e,
        }
        let (server_session_id, server_swapchain_id) =
            match lookup_swapchain_server_ids(&entry, swapchain) {
                Ok(v) => v,
                Err(e) => return e,
            };

        match entry.ipc.with_client(true, |ipc| {
            ipc.call(
                &ReleaseSwapchainImageRequest {
                    session_id: server_session_id,
                    swapchain_id: server_swapchain_id,
                },
                &[],
            )
        }) {
            Ok(_) => XrResult::SUCCESS,
            Err(err) => err,
        }
    })
}
