use std::ffi::c_char;
use std::ptr;

use openxr_sys::platform::{VkDevice, VkInstance, VkPhysicalDevice, VkResult};
use openxr_sys::{
    GraphicsRequirementsVulkanKHR, HandEXT, HandJointLocationsEXT, HandJointSetEXT,
    HandJointsLocateInfoEXT, HandTrackerCreateInfoEXT, HandTrackerEXT, Handle, Instance,
    Result as XrResult, Session, SystemId, Time, VulkanDeviceCreateInfoKHR,
    VulkanGraphicsDeviceGetInfoKHR, VulkanInstanceCreateInfoKHR,
};
use pico_ipc::time::MonotonicNs;

use crate::abi::{ffi_guard, fill_two_call_c_str, mut_checked, ref_checked, validate_struct_type};
use crate::entry::{resolve_space_in_world, validate_system_id};
use crate::hand::HandTrackerState;
use crate::state::{alloc_raw_handle, global_registry, lock_mutex};
use crate::tracking::{timespec_to_xr_time, xr_time_to_timespec};
use crate::vulkan::{
    REQUIRED_VK_DEVICE_EXTENSIONS_STR, REQUIRED_VK_INSTANCE_EXTENSIONS_STR,
    create_vulkan_device_injected, create_vulkan_instance_injected,
    default_vulkan_graphics_requirements, select_vulkan_physical_device,
};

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
