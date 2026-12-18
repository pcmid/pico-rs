//! `pico-openxr`（`libopenxr_pico.so`）：纯同步零 `tokio` OpenXR 1.x Runtime ICD。
//!
//! - 全依赖树彻底零 `tokio`、零 `pico-protocol`、零 `gpui-kit`；
//! - 动态库（`cdylib`）仅导出 `xrNegotiateLoaderRuntimeInterface` 唯一一个定义符号；
//! - 所有跨 FFI C ABI 入口统一经 `std::panic::catch_unwind` 包裹，零 `.unwrap()` / `.expect()`；
//! - 高频追踪经只读 `PICOTRK2` 共享内存无锁读取并按同源 `MonotonicNs` 做 `±100ms` 严格钳制外推；
//! - Swapchain 仅从 `pico-agent` 服务端经 `openxr.sock` 单向导入，绝无本地分配再导出死代码。

pub mod abi;
mod entry;
mod entry_input_ext;
pub mod hand;
pub mod input;
pub mod ipc;
mod state;
pub mod tracking;
pub mod vulkan;

use std::mem::size_of;

use openxr_sys::{
    CURRENT_API_VERSION, CURRENT_LOADER_RUNTIME_VERSION, NegotiateLoaderInfo,
    NegotiateRuntimeRequest, Result as XrResult, Version,
};

pub use pico_ipc::time::MonotonicNs;
pub use pico_ipc::version::IpcVersion;

const SUPPORTED_MAJOR_API_VERSION: u16 = 1;
const MIN_SUPPORTED_API_VERSION: Version = Version::new(1, 0, 0);

/// OpenXR Loader 协商主入口（本动态库唯一 `#[unsafe(no_mangle)]` 导出符号）。
///
/// # Safety
/// 调用方须按 Khronos OpenXR Loader 规范传入对齐的 `NegotiateLoaderInfo` 与可写的 `NegotiateRuntimeRequest` 指针
/// （空指针、未对齐或字段不合法由本函数安全拒绝，绝不崩溃或跨 FFI 栈展开）。
#[unsafe(no_mangle)]
pub unsafe extern "system" fn xrNegotiateLoaderRuntimeInterface(
    loader_info: *const NegotiateLoaderInfo,
    runtime_request: *mut NegotiateRuntimeRequest,
) -> XrResult {
    abi::ffi_guard(|| unsafe { negotiate_inner(loader_info, runtime_request) })
}

unsafe fn negotiate_inner(
    loader_info: *const NegotiateLoaderInfo,
    runtime_request: *mut NegotiateRuntimeRequest,
) -> XrResult {
    if loader_info.is_null() || runtime_request.is_null() {
        return XrResult::ERROR_INITIALIZATION_FAILED;
    }
    if !loader_info.is_aligned() || !runtime_request.is_aligned() {
        return XrResult::ERROR_INITIALIZATION_FAILED;
    }

    // SAFETY: 已校验非空且对齐。
    let info = unsafe { &*loader_info };
    let req = unsafe { &mut *runtime_request };

    if info.struct_type != NegotiateLoaderInfo::TYPE
        || info.struct_version != NegotiateLoaderInfo::VERSION
        || info.struct_size != size_of::<NegotiateLoaderInfo>()
    {
        return XrResult::ERROR_INITIALIZATION_FAILED;
    }

    if req.struct_type != NegotiateRuntimeRequest::TYPE
        || req.struct_version != NegotiateRuntimeRequest::VERSION
        || req.struct_size != size_of::<NegotiateRuntimeRequest>()
    {
        return XrResult::ERROR_INITIALIZATION_FAILED;
    }

    let loader_rt_ver = CURRENT_LOADER_RUNTIME_VERSION as u32;
    if info.min_interface_version > info.max_interface_version
        || loader_rt_ver < info.min_interface_version
        || loader_rt_ver > info.max_interface_version
    {
        return XrResult::ERROR_INITIALIZATION_FAILED;
    }

    if info.min_api_version > info.max_api_version {
        return XrResult::ERROR_API_VERSION_UNSUPPORTED;
    }

    let Some(negotiated_api_version) =
        select_compatible_api_version(info.min_api_version, info.max_api_version)
    else {
        return XrResult::ERROR_API_VERSION_UNSUPPORTED;
    };

    req.runtime_interface_version = loader_rt_ver;
    req.runtime_api_version = negotiated_api_version;
    req.get_instance_proc_addr = Some(entry::xr_get_instance_proc_addr);

    XrResult::SUCCESS
}

fn select_compatible_api_version(min_ver: Version, max_ver: Version) -> Option<Version> {
    if max_ver < MIN_SUPPORTED_API_VERSION {
        return None;
    }
    if min_ver.major() > SUPPORTED_MAJOR_API_VERSION {
        return None;
    }
    let candidate = if CURRENT_API_VERSION <= max_ver {
        CURRENT_API_VERSION
    } else if max_ver.major() == SUPPORTED_MAJOR_API_VERSION {
        max_ver
    } else {
        CURRENT_API_VERSION
    };

    if candidate < min_ver
        || candidate > max_ver
        || candidate.major() != SUPPORTED_MAJOR_API_VERSION
    {
        return None;
    }
    Some(candidate)
}
