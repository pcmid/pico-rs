//! OpenXR 1.x 核心 C ABI 入口：协商分派、Instance、System、Session、Space、Swapchain 与 Frame 循环。
//!
//! 全部 `extern "system"` 函数不带 `#[no_mangle]`，仅通过 `xrGetInstanceProcAddr` 返回函数指针，
//! 且统一使用 `abi::ffi_guard` (`catch_unwind`) 包裹。

use std::collections::{HashMap, VecDeque};
use std::ffi::c_char;
use std::mem::{size_of, transmute};
use std::os::unix::io::AsFd;
use std::ptr;
use std::sync::{Arc, Mutex};

use openxr_sys::{
    ApiLayerProperties, CompositionLayerProjection, CompositionLayerProjectionView, Duration,
    EnvironmentBlendMode, EventDataBuffer, EventDataInteractionProfileChanged,
    EventDataSessionStateChanged, ExtensionProperties, Extent2Df, EyeGazeSampleTimeEXT, FormFactor,
    FrameBeginInfo, FrameEndInfo, FrameState, FrameWaitInfo, GraphicsBindingVulkanKHR, Handle,
    Instance, InstanceCreateInfo, InstanceProperties, MAX_RESULT_STRING_SIZE,
    MAX_STRUCTURE_NAME_SIZE, ReferenceSpaceCreateInfo, ReferenceSpaceType, Result as XrResult,
    Session, SessionBeginInfo, SessionCreateInfo, SessionState, Space, SpaceLocation,
    SpaceVelocity, StructureType, Swapchain, SwapchainCreateInfo, SwapchainImageAcquireInfo,
    SwapchainImageBaseHeader, SwapchainImageReleaseInfo, SwapchainImageVulkanKHR,
    SwapchainImageWaitInfo, SystemEyeGazeInteractionPropertiesEXT, SystemGetInfo,
    SystemHandTrackingPropertiesEXT, SystemId, SystemProperties, Time, Version, View,
    ViewConfigurationProperties, ViewConfigurationType, ViewConfigurationView, ViewLocateInfo,
    ViewState, pfn,
};
use pico_ipc::render::{
    AcquireSwapchainImageRequest, BeginFrameRequest, CreateSessionRequest, CreateSwapchainRequest,
    DestroySessionRequest, DestroySwapchainRequest, EndFrameRequest, EndSessionRequest,
    FrameSyncDesc, ProjectionLayerDesc, ProjectionViewDesc, ReleaseSwapchainImageRequest,
    RenderHeadPoseDesc, SwapchainSubImageRect, WaitFrameRequest, WaitSwapchainImageRequest,
};
use pico_ipc::shm::{
    OPTICAL_FLAG_FLOOR_HEIGHT_VALID, OpticalConfigData, PoseFrameData, Posef, Vec3f,
};
use pico_ipc::time::MonotonicNs;

use crate::abi::{
    ffi_guard, fill_two_call_slice, find_in_next_chain, find_out_next_chain, mut_checked,
    mut_slice_checked, opt_ref_checked, read_c_str, read_fixed_c_str, ref_checked, slice_checked,
    validate_struct_type, write_fixed_c_str,
};
use crate::entry_input_ext;
use crate::input::{BindingSource, PathTable, resolve_pose_target_in_world};
use crate::ipc::connect_and_handshake;
use crate::state::{
    EnabledExtensions, InstanceCore, InstanceEntry, PICO_HMD_SYSTEM_ID, QueuedEvent,
    SUPPORTED_EXTENSIONS, SUPPORTED_SWAPCHAIN_FORMATS, SessionStateEntry, SpaceKind, SpaceState,
    SwapchainState, alloc_raw_handle, global_registry, lock_mutex,
};
use crate::tracking::{
    DEFAULT_EYE_HEIGHT, DEFAULT_EYE_WIDTH, IDENTITY_QUAT, MAX_EYE_HEIGHT, MAX_EYE_WIDTH,
    POSE_FLAGS_TRACKED, ResolvedSpaceState, apply_local_offset, build_stereo_views_with_optics,
    compute_relative_space, normalize_quat, pose_mul, reconstruct_world_head_pose_from_views,
    resolve_motion_pose, resolve_stereo_eye_offsets, shm_pose_to_xr, shm_vec3_to_xr,
    vec3_is_finite, xr_pose_is_valid, xr_pose_to_shm,
};
use crate::vulkan::{
    SessionVulkanContext, SessionVulkanSync, import_server_swapchain_backing,
    query_physical_device_uuid,
};

const MAX_COMPOSITION_LAYERS: u32 = 16;

// =============================================================================
// xrGetInstanceProcAddr 分派入口
// =============================================================================

pub(crate) unsafe extern "system" fn xr_get_instance_proc_addr(
    instance: Instance,
    name: *const c_char,
    function: *mut Option<pfn::VoidFunction>,
) -> XrResult {
    ffi_guard(|| unsafe { get_instance_proc_addr_inner(instance, name, function) })
}

macro_rules! pfn_void {
    ($func:path, $ty:ty) => {{
        // SAFETY: 所有 `extern "system"` OpenXR 函数指针均可安全转为不透明 `pfn::VoidFunction`。
        unsafe { transmute::<$ty, pfn::VoidFunction>($func as $ty) }
    }};
}

unsafe fn get_instance_proc_addr_inner(
    instance: Instance,
    name: *const c_char,
    function: *mut Option<pfn::VoidFunction>,
) -> XrResult {
    let Ok(fn_out) = (unsafe { mut_checked(function) }) else {
        return XrResult::ERROR_VALIDATION_FAILURE;
    };
    *fn_out = None;

    let Ok(fn_name) = (unsafe { read_c_str(name) }) else {
        return XrResult::ERROR_VALIDATION_FAILURE;
    };

    // 1) 全局函数（允许 `instance == Instance::NULL` 或合法实例句柄）
    let global_fn = match fn_name.as_str() {
        "xrGetInstanceProcAddr" => Some(pfn_void!(
            xr_get_instance_proc_addr,
            pfn::GetInstanceProcAddr
        )),
        "xrEnumerateApiLayerProperties" => Some(pfn_void!(
            xr_enumerate_api_layer_properties,
            pfn::EnumerateApiLayerProperties
        )),
        "xrEnumerateInstanceExtensionProperties" => Some(pfn_void!(
            xr_enumerate_instance_extension_properties,
            pfn::EnumerateInstanceExtensionProperties
        )),
        "xrCreateInstance" => Some(pfn_void!(xr_create_instance, pfn::CreateInstance)),
        _ => None,
    };

    if let Some(ptr_val) = global_fn {
        if instance != Instance::NULL {
            let reg = lock_mutex(global_registry());
            if reg.get_instance(instance).is_err() {
                return XrResult::ERROR_HANDLE_INVALID;
            }
        }
        *fn_out = Some(ptr_val);
        return XrResult::SUCCESS;
    }

    // 2) 非全局函数：先判定函数是否已知，再严格校验 `instance` 句柄与已启用扩展
    let known_core = lookup_core_function(&fn_name);
    let known_ext = lookup_extension_function(&fn_name);

    if instance == Instance::NULL {
        return if known_core.is_some() || known_ext.is_some() {
            XrResult::ERROR_HANDLE_INVALID
        } else {
            XrResult::ERROR_FUNCTION_UNSUPPORTED
        };
    }

    let inst_entry = {
        let reg = lock_mutex(global_registry());
        match reg.get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        }
    };

    if let Some(ptr_val) = known_core {
        *fn_out = Some(ptr_val);
        return XrResult::SUCCESS;
    }

    if let Some((required_ext, ptr_val)) = known_ext {
        let enabled = lock_mutex(&inst_entry.core).enabled_extensions;
        let allowed = match required_ext {
            RequiredExt::KhrVulkanEnable => enabled.khr_vulkan_enable,
            RequiredExt::KhrVulkanEnable2 => enabled.khr_vulkan_enable2,
            RequiredExt::KhrConvertTimespecTime => enabled.khr_convert_timespec_time,
            RequiredExt::ExtHandTracking => enabled.ext_hand_tracking,
        };
        if allowed {
            *fn_out = Some(ptr_val);
            return XrResult::SUCCESS;
        }
    }

    XrResult::ERROR_FUNCTION_UNSUPPORTED
}

#[derive(Clone, Copy)]
enum RequiredExt {
    KhrVulkanEnable,
    KhrVulkanEnable2,
    KhrConvertTimespecTime,
    ExtHandTracking,
}

fn lookup_core_function(name: &str) -> Option<pfn::VoidFunction> {
    match name {
        "xrDestroyInstance" => Some(pfn_void!(xr_destroy_instance, pfn::DestroyInstance)),
        "xrGetInstanceProperties" => Some(pfn_void!(
            xr_get_instance_properties,
            pfn::GetInstanceProperties
        )),
        "xrPollEvent" => Some(pfn_void!(xr_poll_event, pfn::PollEvent)),
        "xrResultToString" => Some(pfn_void!(xr_result_to_string, pfn::ResultToString)),
        "xrStructureTypeToString" => Some(pfn_void!(
            xr_structure_type_to_string,
            pfn::StructureTypeToString
        )),
        "xrGetSystem" => Some(pfn_void!(xr_get_system, pfn::GetSystem)),
        "xrGetSystemProperties" => Some(pfn_void!(
            xr_get_system_properties,
            pfn::GetSystemProperties
        )),
        "xrEnumerateEnvironmentBlendModes" => Some(pfn_void!(
            xr_enumerate_environment_blend_modes,
            pfn::EnumerateEnvironmentBlendModes
        )),
        "xrEnumerateViewConfigurations" => Some(pfn_void!(
            xr_enumerate_view_configurations,
            pfn::EnumerateViewConfigurations
        )),
        "xrGetViewConfigurationProperties" => Some(pfn_void!(
            xr_get_view_configuration_properties,
            pfn::GetViewConfigurationProperties
        )),
        "xrEnumerateViewConfigurationViews" => Some(pfn_void!(
            xr_enumerate_view_configuration_views,
            pfn::EnumerateViewConfigurationViews
        )),
        "xrCreateSession" => Some(pfn_void!(xr_create_session, pfn::CreateSession)),
        "xrDestroySession" => Some(pfn_void!(xr_destroy_session, pfn::DestroySession)),
        "xrEnumerateReferenceSpaces" => Some(pfn_void!(
            xr_enumerate_reference_spaces,
            pfn::EnumerateReferenceSpaces
        )),
        "xrCreateReferenceSpace" => Some(pfn_void!(
            xr_create_reference_space,
            pfn::CreateReferenceSpace
        )),
        "xrGetReferenceSpaceBoundsRect" => Some(pfn_void!(
            xr_get_reference_space_bounds_rect,
            pfn::GetReferenceSpaceBoundsRect
        )),
        "xrCreateActionSpace" => Some(pfn_void!(xr_create_action_space, pfn::CreateActionSpace)),
        "xrLocateSpace" => Some(pfn_void!(xr_locate_space, pfn::LocateSpace)),
        "xrDestroySpace" => Some(pfn_void!(xr_destroy_space, pfn::DestroySpace)),
        "xrEnumerateSwapchainFormats" => Some(pfn_void!(
            xr_enumerate_swapchain_formats,
            pfn::EnumerateSwapchainFormats
        )),
        "xrCreateSwapchain" => Some(pfn_void!(xr_create_swapchain, pfn::CreateSwapchain)),
        "xrDestroySwapchain" => Some(pfn_void!(xr_destroy_swapchain, pfn::DestroySwapchain)),
        "xrEnumerateSwapchainImages" => Some(pfn_void!(
            xr_enumerate_swapchain_images,
            pfn::EnumerateSwapchainImages
        )),
        "xrAcquireSwapchainImage" => Some(pfn_void!(
            xr_acquire_swapchain_image,
            pfn::AcquireSwapchainImage
        )),
        "xrWaitSwapchainImage" => Some(pfn_void!(xr_wait_swapchain_image, pfn::WaitSwapchainImage)),
        "xrReleaseSwapchainImage" => Some(pfn_void!(
            xr_release_swapchain_image,
            pfn::ReleaseSwapchainImage
        )),
        "xrBeginSession" => Some(pfn_void!(xr_begin_session, pfn::BeginSession)),
        "xrEndSession" => Some(pfn_void!(xr_end_session, pfn::EndSession)),
        "xrRequestExitSession" => Some(pfn_void!(xr_request_exit_session, pfn::RequestExitSession)),
        "xrWaitFrame" => Some(pfn_void!(xr_wait_frame, pfn::WaitFrame)),
        "xrBeginFrame" => Some(pfn_void!(xr_begin_frame, pfn::BeginFrame)),
        "xrEndFrame" => Some(pfn_void!(xr_end_frame, pfn::EndFrame)),
        "xrLocateViews" => Some(pfn_void!(xr_locate_views, pfn::LocateViews)),
        "xrStringToPath" => Some(pfn_void!(
            entry_input_ext::xr_string_to_path,
            pfn::StringToPath
        )),
        "xrPathToString" => Some(pfn_void!(
            entry_input_ext::xr_path_to_string,
            pfn::PathToString
        )),
        "xrCreateActionSet" => Some(pfn_void!(
            entry_input_ext::xr_create_action_set,
            pfn::CreateActionSet
        )),
        "xrDestroyActionSet" => Some(pfn_void!(
            entry_input_ext::xr_destroy_action_set,
            pfn::DestroyActionSet
        )),
        "xrCreateAction" => Some(pfn_void!(
            entry_input_ext::xr_create_action,
            pfn::CreateAction
        )),
        "xrDestroyAction" => Some(pfn_void!(
            entry_input_ext::xr_destroy_action,
            pfn::DestroyAction
        )),
        "xrSuggestInteractionProfileBindings" => Some(pfn_void!(
            entry_input_ext::xr_suggest_interaction_profile_bindings,
            pfn::SuggestInteractionProfileBindings
        )),
        "xrAttachSessionActionSets" => Some(pfn_void!(
            entry_input_ext::xr_attach_session_action_sets,
            pfn::AttachSessionActionSets
        )),
        "xrGetCurrentInteractionProfile" => Some(pfn_void!(
            entry_input_ext::xr_get_current_interaction_profile,
            pfn::GetCurrentInteractionProfile
        )),
        "xrGetActionStateBoolean" => Some(pfn_void!(
            entry_input_ext::xr_get_action_state_boolean,
            pfn::GetActionStateBoolean
        )),
        "xrGetActionStateFloat" => Some(pfn_void!(
            entry_input_ext::xr_get_action_state_float,
            pfn::GetActionStateFloat
        )),
        "xrGetActionStateVector2f" => Some(pfn_void!(
            entry_input_ext::xr_get_action_state_vector2f,
            pfn::GetActionStateVector2f
        )),
        "xrGetActionStatePose" => Some(pfn_void!(
            entry_input_ext::xr_get_action_state_pose,
            pfn::GetActionStatePose
        )),
        "xrSyncActions" => Some(pfn_void!(
            entry_input_ext::xr_sync_actions,
            pfn::SyncActions
        )),
        "xrEnumerateBoundSourcesForAction" => Some(pfn_void!(
            entry_input_ext::xr_enumerate_bound_sources_for_action,
            pfn::EnumerateBoundSourcesForAction
        )),
        "xrGetInputSourceLocalizedName" => Some(pfn_void!(
            entry_input_ext::xr_get_input_source_localized_name,
            pfn::GetInputSourceLocalizedName
        )),
        "xrApplyHapticFeedback" => Some(pfn_void!(
            entry_input_ext::xr_apply_haptic_feedback,
            pfn::ApplyHapticFeedback
        )),
        "xrStopHapticFeedback" => Some(pfn_void!(
            entry_input_ext::xr_stop_haptic_feedback,
            pfn::StopHapticFeedback
        )),
        _ => None,
    }
}

fn lookup_extension_function(name: &str) -> Option<(RequiredExt, pfn::VoidFunction)> {
    match name {
        "xrGetVulkanInstanceExtensionsKHR" => Some((
            RequiredExt::KhrVulkanEnable,
            pfn_void!(
                entry_input_ext::xr_get_vulkan_instance_extensions_khr,
                pfn::GetVulkanInstanceExtensionsKHR
            ),
        )),
        "xrGetVulkanDeviceExtensionsKHR" => Some((
            RequiredExt::KhrVulkanEnable,
            pfn_void!(
                entry_input_ext::xr_get_vulkan_device_extensions_khr,
                pfn::GetVulkanDeviceExtensionsKHR
            ),
        )),
        "xrGetVulkanGraphicsDeviceKHR" => Some((
            RequiredExt::KhrVulkanEnable,
            pfn_void!(
                entry_input_ext::xr_get_vulkan_graphics_device_khr,
                pfn::GetVulkanGraphicsDeviceKHR
            ),
        )),
        "xrGetVulkanGraphicsRequirementsKHR" => Some((
            RequiredExt::KhrVulkanEnable,
            pfn_void!(
                entry_input_ext::xr_get_vulkan_graphics_requirements_khr,
                pfn::GetVulkanGraphicsRequirementsKHR
            ),
        )),
        "xrCreateVulkanInstanceKHR" => Some((
            RequiredExt::KhrVulkanEnable2,
            pfn_void!(
                entry_input_ext::xr_create_vulkan_instance_khr,
                pfn::CreateVulkanInstanceKHR
            ),
        )),
        "xrCreateVulkanDeviceKHR" => Some((
            RequiredExt::KhrVulkanEnable2,
            pfn_void!(
                entry_input_ext::xr_create_vulkan_device_khr,
                pfn::CreateVulkanDeviceKHR
            ),
        )),
        "xrGetVulkanGraphicsDevice2KHR" => Some((
            RequiredExt::KhrVulkanEnable2,
            pfn_void!(
                entry_input_ext::xr_get_vulkan_graphics_device2_khr,
                pfn::GetVulkanGraphicsDevice2KHR
            ),
        )),
        "xrGetVulkanGraphicsRequirements2KHR" => Some((
            RequiredExt::KhrVulkanEnable2,
            pfn_void!(
                entry_input_ext::xr_get_vulkan_graphics_requirements2_khr,
                pfn::GetVulkanGraphicsRequirements2KHR
            ),
        )),
        "xrConvertTimeToTimespecTimeKHR" => Some((
            RequiredExt::KhrConvertTimespecTime,
            pfn_void!(
                entry_input_ext::xr_convert_time_to_timespec_time_khr,
                pfn::ConvertTimeToTimespecTimeKHR
            ),
        )),
        "xrConvertTimespecTimeToTimeKHR" => Some((
            RequiredExt::KhrConvertTimespecTime,
            pfn_void!(
                entry_input_ext::xr_convert_timespec_time_to_time_khr,
                pfn::ConvertTimespecTimeToTimeKHR
            ),
        )),
        "xrCreateHandTrackerEXT" => Some((
            RequiredExt::ExtHandTracking,
            pfn_void!(
                entry_input_ext::xr_create_hand_tracker_ext,
                pfn::CreateHandTrackerEXT
            ),
        )),
        "xrDestroyHandTrackerEXT" => Some((
            RequiredExt::ExtHandTracking,
            pfn_void!(
                entry_input_ext::xr_destroy_hand_tracker_ext,
                pfn::DestroyHandTrackerEXT
            ),
        )),
        "xrLocateHandJointsEXT" => Some((
            RequiredExt::ExtHandTracking,
            pfn_void!(
                entry_input_ext::xr_locate_hand_joints_ext,
                pfn::LocateHandJointsEXT
            ),
        )),
        _ => None,
    }
}

// =============================================================================
// 全局枚举与 Instance 生命周期
// =============================================================================

unsafe extern "system" fn xr_enumerate_api_layer_properties(
    _property_capacity_input: u32,
    property_count_output: *mut u32,
    _properties: *mut ApiLayerProperties,
) -> XrResult {
    ffi_guard(|| unsafe {
        let Ok(count_out) = mut_checked(property_count_output) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        *count_out = 0;
        XrResult::SUCCESS
    })
}

unsafe extern "system" fn xr_enumerate_instance_extension_properties(
    layer_name: *const c_char,
    property_capacity_input: u32,
    property_count_output: *mut u32,
    properties: *mut ExtensionProperties,
) -> XrResult {
    ffi_guard(|| unsafe {
        if !layer_name.is_null() {
            return XrResult::ERROR_API_LAYER_NOT_PRESENT;
        }
        let Ok(count_out) = mut_checked(property_count_output) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        let total = SUPPORTED_EXTENSIONS.len() as u32;
        *count_out = total;
        if property_capacity_input == 0 {
            return XrResult::SUCCESS;
        }
        if property_capacity_input < total {
            return XrResult::ERROR_SIZE_INSUFFICIENT;
        }
        let Ok(out_slice) = mut_slice_checked(properties, property_capacity_input) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        for (dst, ext) in out_slice.iter_mut().zip(SUPPORTED_EXTENSIONS.iter()) {
            if validate_struct_type(dst.ty, ExtensionProperties::TYPE).is_err() {
                return XrResult::ERROR_VALIDATION_FAILURE;
            }
            write_fixed_c_str(&mut dst.extension_name, ext.name);
            dst.extension_version = ext.spec_version;
        }
        XrResult::SUCCESS
    })
}

unsafe extern "system" fn xr_create_instance(
    create_info: *const InstanceCreateInfo,
    instance_out: *mut Instance,
) -> XrResult {
    ffi_guard(|| unsafe {
        let Ok(out_ref) = mut_checked(instance_out) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        *out_ref = Instance::NULL;

        let Ok(info) = ref_checked(create_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, InstanceCreateInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let app_name = match read_fixed_c_str(&info.application_info.application_name) {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => return XrResult::ERROR_NAME_INVALID,
            Err(e) => return e,
        };
        if read_fixed_c_str(&info.application_info.engine_name).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }

        let api_ver = info.application_info.api_version;
        if api_ver.major() != 1 || api_ver.minor() > 1 {
            return XrResult::ERROR_API_VERSION_UNSUPPORTED;
        }

        if info.enabled_api_layer_count > 0 {
            if slice_checked(info.enabled_api_layer_names, info.enabled_api_layer_count).is_err() {
                return XrResult::ERROR_VALIDATION_FAILURE;
            }
            return XrResult::ERROR_API_LAYER_NOT_PRESENT;
        }

        let ext_ptrs =
            match slice_checked(info.enabled_extension_names, info.enabled_extension_count) {
                Ok(s) => s,
                Err(e) => return e,
            };
        let mut enabled_extensions = EnabledExtensions::default();
        for &ptr_i in ext_ptrs {
            let ext_name = match read_c_str(ptr_i) {
                Ok(s) => s,
                Err(e) => return e,
            };
            if let Err(e) = enabled_extensions.enable_by_name(&ext_name) {
                return e;
            }
        }

        let (ipc_pool, shm_reader, runtime_name, recommended_eye_opt) =
            match connect_and_handshake(&app_name) {
                Ok(v) => v,
                Err(e) => return e,
            };
        let recommended_eye_extent = match recommended_eye_opt {
            Some((w, h)) => (w.clamp(64, MAX_EYE_WIDTH), h.clamp(64, MAX_EYE_HEIGHT)),
            None => (DEFAULT_EYE_WIDTH, DEFAULT_EYE_HEIGHT),
        };

        let mut reg = lock_mutex(global_registry());
        let raw_handle = reg.alloc_raw_handle();
        let handle = Instance::from_raw(raw_handle);

        let core = InstanceCore {
            handle,
            runtime_name: if runtime_name.is_empty() {
                "pico-rs OpenXR Runtime".to_owned()
            } else {
                runtime_name
            },
            recommended_eye_extent,
            enabled_extensions,
            system_queried: false,
            vulkan_graphics_requirements_queried: false,
            cached_vk_gipa: None,
            cached_vk_instance: None,
            system_vulkan_lib: None,
            paths: PathTable::default(),
            events: VecDeque::new(),
            sessions: HashMap::new(),
            spaces: HashMap::new(),
            swapchains: HashMap::new(),
            action_sets: HashMap::new(),
            actions: HashMap::new(),
            suggested_bindings: std::collections::BTreeMap::new(),
            hand_trackers: HashMap::new(),
        };

        let entry = Arc::new(InstanceEntry {
            shm: Arc::new(shm_reader),
            ipc: ipc_pool,
            core: Mutex::new(core),
        });
        reg.insert_instance(raw_handle, entry);
        *out_ref = handle;
        XrResult::SUCCESS
    })
}

unsafe extern "system" fn xr_destroy_instance(instance: Instance) -> XrResult {
    ffi_guard(|| {
        if instance == Instance::NULL {
            return XrResult::ERROR_HANDLE_INVALID;
        }
        let Some(entry) =
            lock_mutex(global_registry()).remove_instance_cascade(instance.into_raw())
        else {
            return XrResult::ERROR_HANDLE_INVALID;
        };

        // 在 `entry.core` 锁外执行全部 Vulkan 资源与 `VkFence` 回收，避免销毁期间持锁阻塞其他线程。
        let (remaining_server_sessions, _deferred_swapchains, _deferred_sessions) = {
            let mut core = lock_mutex(&entry.core);
            let swapchains: Vec<SwapchainState> =
                core.swapchains.drain().map(|(_, sc)| sc).collect();
            core.spaces.clear();
            core.hand_trackers.clear();
            let sessions: Vec<SessionStateEntry> = core.sessions.drain().map(|(_, s)| s).collect();
            let server_ids: Vec<u64> = sessions.iter().map(|s| s.server_session_id).collect();
            (server_ids, swapchains, sessions)
        };

        let mut last_err: Option<XrResult> = None;
        for server_session_id in remaining_server_sessions {
            if let Err(err) = entry.ipc.with_client(false, |ipc| {
                ipc.call(
                    &DestroySessionRequest {
                        session_id: server_session_id,
                    },
                    &[],
                )
            }) {
                last_err = Some(err);
            }
        }

        last_err.unwrap_or(XrResult::SUCCESS)
    })
}

unsafe extern "system" fn xr_get_instance_properties(
    instance: Instance,
    instance_properties: *mut InstanceProperties,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(props) = mut_checked(instance_properties) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(props.ty, InstanceProperties::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let core = lock_mutex(&entry.core);
        props.runtime_version = Version::new(0, 2, 0);
        write_fixed_c_str(&mut props.runtime_name, &core.runtime_name);
        XrResult::SUCCESS
    })
}

unsafe extern "system" fn xr_poll_event(
    instance: Instance,
    event_data: *mut EventDataBuffer,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(buf) = mut_checked(event_data) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(buf.ty, EventDataBuffer::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let next_event = lock_mutex(&entry.core).events.pop_front();
        let Some(ev) = next_event else {
            return XrResult::EVENT_UNAVAILABLE;
        };
        match ev {
            QueuedEvent::SessionStateChanged {
                session,
                state,
                time,
            } => {
                const _: () = assert!(
                    size_of::<EventDataSessionStateChanged>() <= size_of::<EventDataBuffer>()
                );
                let out = EventDataSessionStateChanged {
                    ty: EventDataSessionStateChanged::TYPE,
                    next: ptr::null(),
                    session,
                    state,
                    time,
                };
                ptr::write(
                    (buf as *mut EventDataBuffer).cast::<EventDataSessionStateChanged>(),
                    out,
                );
            }
            QueuedEvent::InteractionProfileChanged { session } => {
                const _: () = assert!(
                    size_of::<EventDataInteractionProfileChanged>() <= size_of::<EventDataBuffer>()
                );
                let out = EventDataInteractionProfileChanged {
                    ty: EventDataInteractionProfileChanged::TYPE,
                    next: ptr::null(),
                    session,
                };
                ptr::write(
                    (buf as *mut EventDataBuffer).cast::<EventDataInteractionProfileChanged>(),
                    out,
                );
            }
        }
        XrResult::SUCCESS
    })
}

unsafe extern "system" fn xr_result_to_string(
    instance: Instance,
    value: XrResult,
    buffer: *mut c_char,
) -> XrResult {
    ffi_guard(|| unsafe {
        if lock_mutex(global_registry())
            .get_instance(instance)
            .is_err()
        {
            return XrResult::ERROR_HANDLE_INVALID;
        }
        let Ok(dst) = mut_slice_checked(buffer, MAX_RESULT_STRING_SIZE as u32) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        let text = format!("XR_{value:?}");
        write_fixed_c_str(dst, &text);
        XrResult::SUCCESS
    })
}

unsafe extern "system" fn xr_structure_type_to_string(
    instance: Instance,
    value: StructureType,
    buffer: *mut c_char,
) -> XrResult {
    ffi_guard(|| unsafe {
        if lock_mutex(global_registry())
            .get_instance(instance)
            .is_err()
        {
            return XrResult::ERROR_HANDLE_INVALID;
        }
        let Ok(dst) = mut_slice_checked(buffer, MAX_STRUCTURE_NAME_SIZE as u32) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        let text = format!("XR_TYPE_{value:?}");
        write_fixed_c_str(dst, &text);
        XrResult::SUCCESS
    })
}

// =============================================================================
// System 与 ViewConfiguration
// =============================================================================

unsafe extern "system" fn xr_get_system(
    instance: Instance,
    get_info: *const SystemGetInfo,
    system_id_out: *mut SystemId,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(info) = ref_checked(get_info) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(info.ty, SystemGetInfo::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let Ok(out_ref) = mut_checked(system_id_out) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if info.form_factor != FormFactor::HEAD_MOUNTED_DISPLAY {
            return XrResult::ERROR_FORM_FACTOR_UNSUPPORTED;
        }
        lock_mutex(&entry.core).system_queried = true;
        *out_ref = SystemId::from_raw(PICO_HMD_SYSTEM_ID);
        XrResult::SUCCESS
    })
}

pub(crate) fn validate_system_id(core: &InstanceCore, system_id: SystemId) -> Result<(), XrResult> {
    if !core.system_queried || system_id.into_raw() != PICO_HMD_SYSTEM_ID {
        return Err(XrResult::ERROR_SYSTEM_INVALID);
    }
    Ok(())
}

unsafe extern "system" fn xr_get_system_properties(
    instance: Instance,
    system_id: SystemId,
    properties: *mut SystemProperties,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let Ok(props) = mut_checked(properties) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(props.ty, SystemProperties::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let enabled = {
            let core = lock_mutex(&entry.core);
            if let Err(e) = validate_system_id(&core, system_id) {
                return e;
            }
            core.enabled_extensions
        };

        props.system_id = system_id;
        props.vendor_id = 0x2D40;
        write_fixed_c_str(&mut props.system_name, "PICO OpenXR HMD");
        props.graphics_properties.max_swapchain_image_width = MAX_EYE_WIDTH;
        props.graphics_properties.max_swapchain_image_height = MAX_EYE_HEIGHT;
        props.graphics_properties.max_layer_count = MAX_COMPOSITION_LAYERS;
        props.tracking_properties.orientation_tracking = openxr_sys::Bool32::from_raw(1);
        props.tracking_properties.position_tracking = openxr_sys::Bool32::from_raw(1);

        if enabled.ext_hand_tracking {
            match find_out_next_chain(props.next, SystemHandTrackingPropertiesEXT::TYPE) {
                Ok(Some(node)) => {
                    let p = node.cast::<SystemHandTrackingPropertiesEXT>();
                    if !p.is_aligned() {
                        return XrResult::ERROR_VALIDATION_FAILURE;
                    }
                    (*p).supports_hand_tracking = openxr_sys::Bool32::from_raw(1);
                }
                Ok(None) => {}
                Err(e) => return e,
            }
        }
        if enabled.ext_eye_gaze_interaction {
            match find_out_next_chain(props.next, SystemEyeGazeInteractionPropertiesEXT::TYPE) {
                Ok(Some(node)) => {
                    let p = node.cast::<SystemEyeGazeInteractionPropertiesEXT>();
                    if !p.is_aligned() {
                        return XrResult::ERROR_VALIDATION_FAILURE;
                    }
                    (*p).supports_eye_gaze_interaction = openxr_sys::Bool32::from_raw(1);
                }
                Ok(None) => {}
                Err(e) => return e,
            }
        }

        XrResult::SUCCESS
    })
}

unsafe extern "system" fn xr_enumerate_view_configurations(
    instance: Instance,
    system_id: SystemId,
    view_configuration_type_capacity_input: u32,
    view_configuration_type_count_output: *mut u32,
    view_configuration_types: *mut ViewConfigurationType,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        if let Err(e) = validate_system_id(&lock_mutex(&entry.core), system_id) {
            return e;
        }
        let supported = [ViewConfigurationType::PRIMARY_STEREO];
        fill_two_call_slice(
            &supported,
            view_configuration_type_capacity_input,
            view_configuration_type_count_output,
            view_configuration_types,
        )
    })
}

unsafe extern "system" fn xr_get_view_configuration_properties(
    instance: Instance,
    system_id: SystemId,
    view_configuration_type: ViewConfigurationType,
    configuration_properties: *mut ViewConfigurationProperties,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        if let Err(e) = validate_system_id(&lock_mutex(&entry.core), system_id) {
            return e;
        }
        if view_configuration_type != ViewConfigurationType::PRIMARY_STEREO {
            return XrResult::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
        }
        let Ok(props) = mut_checked(configuration_properties) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
        if validate_struct_type(props.ty, ViewConfigurationProperties::TYPE).is_err() {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        props.view_configuration_type = ViewConfigurationType::PRIMARY_STEREO;
        props.fov_mutable = openxr_sys::Bool32::from_raw(1);
        XrResult::SUCCESS
    })
}

unsafe extern "system" fn xr_enumerate_view_configuration_views(
    instance: Instance,
    system_id: SystemId,
    view_configuration_type: ViewConfigurationType,
    view_capacity_input: u32,
    view_count_output: *mut u32,
    views: *mut ViewConfigurationView,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let (rec_w, rec_h) = {
            let core = lock_mutex(&entry.core);
            if let Err(e) = validate_system_id(&core, system_id) {
                return e;
            }
            core.recommended_eye_extent
        };
        if view_configuration_type != ViewConfigurationType::PRIMARY_STEREO {
            return XrResult::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
        }
        let Ok(count_out) = mut_checked(view_count_output) else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };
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
        for view in out_views.iter_mut().take(2) {
            if validate_struct_type(view.ty, ViewConfigurationView::TYPE).is_err() {
                return XrResult::ERROR_VALIDATION_FAILURE;
            }
            view.recommended_image_rect_width = rec_w;
            view.max_image_rect_width = MAX_EYE_WIDTH;
            view.recommended_image_rect_height = rec_h;
            view.max_image_rect_height = MAX_EYE_HEIGHT;
            view.recommended_swapchain_sample_count = 1;
            view.max_swapchain_sample_count = 4;
        }
        XrResult::SUCCESS
    })
}

unsafe extern "system" fn xr_enumerate_environment_blend_modes(
    instance: Instance,
    system_id: SystemId,
    view_configuration_type: ViewConfigurationType,
    environment_blend_mode_capacity_input: u32,
    environment_blend_mode_count_output: *mut u32,
    environment_blend_modes: *mut EnvironmentBlendMode,
) -> XrResult {
    ffi_guard(|| unsafe {
        let entry = match lock_mutex(global_registry()).get_instance(instance) {
            Ok(e) => e,
            Err(e) => return e,
        };
        if let Err(e) = validate_system_id(&lock_mutex(&entry.core), system_id) {
            return e;
        }
        if view_configuration_type != ViewConfigurationType::PRIMARY_STEREO {
            return XrResult::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
        }
        let modes = [EnvironmentBlendMode::OPAQUE];
        fill_two_call_slice(
            &modes,
            environment_blend_mode_capacity_input,
            environment_blend_mode_count_output,
            environment_blend_modes,
        )
    })
}

// =============================================================================
// Session 生命周期
// =============================================================================

unsafe extern "system" fn xr_create_session(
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

unsafe extern "system" fn xr_destroy_session(session: Session) -> XrResult {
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

unsafe extern "system" fn xr_begin_session(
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

unsafe extern "system" fn xr_request_exit_session(session: Session) -> XrResult {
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

unsafe extern "system" fn xr_end_session(session: Session) -> XrResult {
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

// =============================================================================
// Space 管理与追踪定位
// =============================================================================

unsafe extern "system" fn xr_enumerate_reference_spaces(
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

unsafe extern "system" fn xr_create_reference_space(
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

unsafe extern "system" fn xr_get_reference_space_bounds_rect(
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

unsafe extern "system" fn xr_create_action_space(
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
fn resolve_session_pose_snapshot(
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

unsafe extern "system" fn xr_locate_space(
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

unsafe extern "system" fn xr_destroy_space(space: Space) -> XrResult {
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

// =============================================================================
// Swapchain 管理（服务端单向 FD 导入 + 四态槽位协同）
// =============================================================================

unsafe extern "system" fn xr_enumerate_swapchain_formats(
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

unsafe extern "system" fn xr_create_swapchain(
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

unsafe extern "system" fn xr_destroy_swapchain(swapchain: Swapchain) -> XrResult {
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

unsafe extern "system" fn xr_enumerate_swapchain_images(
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

unsafe extern "system" fn xr_acquire_swapchain_image(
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

unsafe extern "system" fn xr_wait_swapchain_image(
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

unsafe extern "system" fn xr_release_swapchain_image(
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

unsafe extern "system" fn xr_wait_frame(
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

unsafe extern "system" fn xr_begin_frame(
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

unsafe extern "system" fn xr_end_frame(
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

unsafe extern "system" fn xr_locate_views(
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

#[cfg(test)]
mod tests {
    use super::{advance_frame_wake_deadline, wait_swapchain_ipc_read_timeout};
    use pico_ipc::time::MonotonicNs;
    use std::time::Duration;

    #[test]
    fn advance_frame_wake_deadline_paces_at_exact_display_period_and_reanchors_after_stall() {
        let period: i64 = 11_111_111;
        let t0 = MonotonicNs::from_raw_ns(20_000_000_000);
        let w1 = advance_frame_wake_deadline(None, t0, period);
        assert_eq!(w1.as_ns(), t0.as_ns() + period);

        // 正常节拍：按上一目标时刻 + period 步进，无累加漂移
        let w2 = advance_frame_wake_deadline(
            Some(w1),
            MonotonicNs::from_raw_ns(w1.as_ns() + 80_000),
            period,
        );
        assert_eq!(w2.as_ns(), w1.as_ns() + period);

        // 卡顿超时：候选点已早于 now，重锚定 now + period
        let stalled_now = MonotonicNs::from_raw_ns(w2.as_ns() + period * 2);
        let w3 = advance_frame_wake_deadline(Some(w2), stalled_now, period);
        assert_eq!(w3.as_ns(), stalled_now.as_ns() + period);
    }

    #[test]
    fn wait_swapchain_ipc_read_timeout_preserves_long_finite_and_infinite_waits() {
        assert_eq!(
            wait_swapchain_ipc_read_timeout(i64::MIN),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            wait_swapchain_ipc_read_timeout(-1),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            wait_swapchain_ipc_read_timeout(0),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            wait_swapchain_ipc_read_timeout(1_000_000),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            wait_swapchain_ipc_read_timeout(30_000_000_000),
            Some(Duration::from_secs(35))
        );
        // > 60s 有限超时绝不能被硬截断到 60s，必须始终高于服务端实际等待时长
        assert_eq!(
            wait_swapchain_ipc_read_timeout(90_000_000_000),
            Some(Duration::from_secs(95))
        );
        assert_eq!(
            wait_swapchain_ipc_read_timeout(600_000_000_000),
            Some(Duration::from_secs(605))
        );
        // XR_INFINITE_DURATION (i64::MAX) 不设客户端 SO_RCVTIMEO 截断
        assert_eq!(wait_swapchain_ipc_read_timeout(i64::MAX), None);
    }
}
