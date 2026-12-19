//! OpenXR 1.x 输入/Action/触觉、Vulkan 扩展注入、`timespec` 转换与 26 关节手势追踪入口。

mod action_state_and_haptics;
mod actions_and_paths;
mod vulkan_time_and_hand;

pub(crate) use self::action_state_and_haptics::{
    xr_apply_haptic_feedback, xr_enumerate_bound_sources_for_action, xr_get_action_state_boolean,
    xr_get_action_state_float, xr_get_action_state_pose, xr_get_action_state_vector2f,
    xr_get_input_source_localized_name, xr_stop_haptic_feedback,
};
pub(crate) use self::actions_and_paths::{
    xr_attach_session_action_sets, xr_create_action, xr_create_action_set, xr_destroy_action,
    xr_destroy_action_set, xr_get_current_interaction_profile, xr_path_to_string,
    xr_string_to_path, xr_suggest_interaction_profile_bindings, xr_sync_actions,
};
pub(crate) use self::vulkan_time_and_hand::{
    xr_convert_time_to_timespec_time_khr, xr_convert_timespec_time_to_time_khr,
    xr_create_hand_tracker_ext, xr_create_vulkan_device_khr, xr_create_vulkan_instance_khr,
    xr_destroy_hand_tracker_ext, xr_get_vulkan_device_extensions_khr,
    xr_get_vulkan_graphics_device_khr, xr_get_vulkan_graphics_device2_khr,
    xr_get_vulkan_graphics_requirements_khr, xr_get_vulkan_graphics_requirements2_khr,
    xr_get_vulkan_instance_extensions_khr, xr_locate_hand_joints_ext,
};
