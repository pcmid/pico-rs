//! OpenXR 路径表、6 套主流手柄 Interaction Profile（外加 PICO Neo 3 与眼动追踪 Profile）、
//! ActionSet/Action 状态同步、位姿绑定解析与触觉反馈管理。

mod profiles;
mod session_sync;
mod types;

pub use self::profiles::resolve_profile_binding_path;
pub use self::session_sync::{
    ActionSetState, ActionStateDef, SessionInputState, SuggestedBindingEntry, SyncedBoolState,
    SyncedFloatState, SyncedVec2State, resolve_pose_target_in_world,
};
pub use self::types::{
    ANALOG_CLICK_THRESHOLD, AnalogAxisKind, BindingSource, CONTROLLER_AIM_OFFSET_LOCAL, HandSide,
    InteractionProfileKind, PROFILE_EXT_EYE_GAZE, PROFILE_HTC_VIVE, PROFILE_KHR_SIMPLE,
    PROFILE_MICROSOFT_MOTION, PROFILE_OCULUS_TOUCH, PROFILE_PICO_NEO3, PROFILE_PICO4,
    PROFILE_VALVE_INDEX, PathTable, PoseTarget, TopLevelUser, USER_EYES_EXT, USER_HAND_LEFT,
    USER_HAND_RIGHT, bool32, controller_buttons, validate_xr_identifier, validate_xr_path_str,
};

#[cfg(test)]
mod tests {
    use openxr_sys::Result as XrResult;

    use super::*;

    #[test]
    fn validate_xr_path_enforces_khronos_syntax_rules() {
        assert!(validate_xr_path_str("/user/hand/left").is_ok());
        assert!(validate_xr_path_str("/interaction_profiles/bytedance/pico4_controller").is_ok());
        assert_eq!(
            validate_xr_path_str(""),
            Err(XrResult::ERROR_PATH_FORMAT_INVALID)
        );
        assert_eq!(
            validate_xr_path_str("user/hand/left"),
            Err(XrResult::ERROR_PATH_FORMAT_INVALID)
        );
        assert_eq!(
            validate_xr_path_str("/user/hand/left/"),
            Err(XrResult::ERROR_PATH_FORMAT_INVALID)
        );
        assert_eq!(
            validate_xr_path_str("/user//hand"),
            Err(XrResult::ERROR_PATH_FORMAT_INVALID)
        );
        assert_eq!(
            validate_xr_path_str("/user/../hand"),
            Err(XrResult::ERROR_PATH_FORMAT_INVALID)
        );
        assert_eq!(
            validate_xr_path_str("/user/Hand/Left"),
            Err(XrResult::ERROR_PATH_FORMAT_INVALID)
        );
    }

    #[test]
    fn all_profiles_resolve_valid_paths_and_reject_unsupported_paths() {
        assert!(
            resolve_profile_binding_path(
                InteractionProfileKind::Pico4Controller,
                "/user/hand/left/input/x/click"
            )
            .is_some()
        );
        assert!(
            resolve_profile_binding_path(
                InteractionProfileKind::Pico4Controller,
                "/user/hand/left/input/a/click"
            )
            .is_none()
        );
        assert!(
            resolve_profile_binding_path(
                InteractionProfileKind::ValveIndex,
                "/user/hand/left/input/a/click"
            )
            .is_some()
        );
        assert!(
            resolve_profile_binding_path(
                InteractionProfileKind::ExtEyeGaze,
                "/user/eyes_ext/input/gaze_ext/pose"
            )
            .is_some()
        );
        assert!(
            resolve_profile_binding_path(
                InteractionProfileKind::KhrSimple,
                "/user/hand/right/input/thumbstick"
            )
            .is_none()
        );
    }
}
