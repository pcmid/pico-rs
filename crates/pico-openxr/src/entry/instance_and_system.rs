use std::collections::{HashMap, VecDeque};
use std::ffi::c_char;
use std::mem::size_of;
use std::ptr;
use std::sync::{Arc, Mutex};

use openxr_sys::{
    ApiLayerProperties, EnvironmentBlendMode, EventDataBuffer, EventDataInteractionProfileChanged,
    EventDataSessionStateChanged, ExtensionProperties, FormFactor, Handle, Instance,
    InstanceCreateInfo, InstanceProperties, MAX_RESULT_STRING_SIZE, MAX_STRUCTURE_NAME_SIZE,
    Result as XrResult, StructureType, SystemEyeGazeInteractionPropertiesEXT, SystemGetInfo,
    SystemHandTrackingPropertiesEXT, SystemId, SystemProperties, Version,
    ViewConfigurationProperties, ViewConfigurationType, ViewConfigurationView,
};
use pico_ipc::render::DestroySessionRequest;

use crate::abi::{
    ffi_guard, fill_two_call_slice, find_out_next_chain, mut_checked, mut_slice_checked,
    read_c_str, read_fixed_c_str, ref_checked, slice_checked, validate_struct_type,
    write_fixed_c_str,
};
use crate::input::PathTable;
use crate::ipc::connect_and_handshake;
use crate::state::{
    EnabledExtensions, InstanceCore, InstanceEntry, PICO_HMD_SYSTEM_ID, QueuedEvent,
    SUPPORTED_EXTENSIONS, SessionStateEntry, SwapchainState, global_registry, lock_mutex,
};
use crate::tracking::{DEFAULT_EYE_HEIGHT, DEFAULT_EYE_WIDTH, MAX_EYE_HEIGHT, MAX_EYE_WIDTH};

use super::MAX_COMPOSITION_LAYERS;

// =============================================================================
// 全局枚举与 Instance 生命周期
// =============================================================================

pub(super) unsafe extern "system" fn xr_enumerate_api_layer_properties(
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

pub(super) unsafe extern "system" fn xr_enumerate_instance_extension_properties(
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

pub(super) unsafe extern "system" fn xr_create_instance(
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

pub(super) unsafe extern "system" fn xr_destroy_instance(instance: Instance) -> XrResult {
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

pub(super) unsafe extern "system" fn xr_get_instance_properties(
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

pub(super) unsafe extern "system" fn xr_poll_event(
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

pub(super) unsafe extern "system" fn xr_result_to_string(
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

pub(super) unsafe extern "system" fn xr_structure_type_to_string(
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

pub(super) unsafe extern "system" fn xr_get_system(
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

pub(super) unsafe extern "system" fn xr_get_system_properties(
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

pub(super) unsafe extern "system" fn xr_enumerate_view_configurations(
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

pub(super) unsafe extern "system" fn xr_get_view_configuration_properties(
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

pub(super) unsafe extern "system" fn xr_enumerate_view_configuration_views(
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

pub(super) unsafe extern "system" fn xr_enumerate_environment_blend_modes(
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
