use std::ffi::c_char;
use std::mem::transmute;

use openxr_sys::{Handle, Instance, Result as XrResult, pfn};

use crate::abi::{ffi_guard, mut_checked, read_c_str};
use crate::entry_input_ext;
use crate::state::{global_registry, lock_mutex};

use super::frame::{xr_begin_frame, xr_end_frame, xr_locate_views, xr_wait_frame};
use super::instance_and_system::{
    xr_create_instance, xr_destroy_instance, xr_enumerate_api_layer_properties,
    xr_enumerate_environment_blend_modes, xr_enumerate_instance_extension_properties,
    xr_enumerate_view_configuration_views, xr_enumerate_view_configurations,
    xr_get_instance_properties, xr_get_system, xr_get_system_properties,
    xr_get_view_configuration_properties, xr_poll_event, xr_result_to_string,
    xr_structure_type_to_string,
};
use super::session::{
    xr_begin_session, xr_create_session, xr_destroy_session, xr_end_session,
    xr_request_exit_session,
};
use super::space::{
    xr_create_action_space, xr_create_reference_space, xr_destroy_space,
    xr_enumerate_reference_spaces, xr_get_reference_space_bounds_rect, xr_locate_space,
};
use super::swapchain::{
    xr_acquire_swapchain_image, xr_create_swapchain, xr_destroy_swapchain,
    xr_enumerate_swapchain_formats, xr_enumerate_swapchain_images, xr_release_swapchain_image,
    xr_wait_swapchain_image,
};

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
