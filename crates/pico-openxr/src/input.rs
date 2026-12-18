//! OpenXR 路径表、6 套主流手柄 Interaction Profile（外加 PICO Neo 3 与眼动追踪 Profile）、
//! ActionSet/Action 状态同步、位姿绑定解析与触觉反馈管理。

use std::collections::{BTreeMap, HashMap, HashSet};

use openxr_sys::{
    Action, ActionSet, ActionType, Bool32, Handle, MAX_PATH_LENGTH, Path, Result as XrResult, Time,
    Vector2f as XrVector2f,
};
use pico_ipc::shm::{ControllerInputState, PoseFrameData, Posef, Vec3f};
use pico_ipc::time::MonotonicNs;

use crate::tracking::{
    IDENTITY_QUAT, ResolvedSpaceState, apply_local_offset, resolve_motion_pose,
};

/// `PICOTRK2` 手柄按键位域（与 `ControllerInputState.buttons_pressed` / `buttons_touched` 对齐）。
pub mod controller_buttons {
    pub const A_OR_X: u64 = 1 << 0;
    pub const B_OR_Y: u64 = 1 << 1;
    pub const MENU: u64 = 1 << 2;
    pub const SYSTEM: u64 = 1 << 3;
    pub const THUMBSTICK: u64 = 1 << 4;
    pub const TRIGGER: u64 = 1 << 5;
    pub const GRIP: u64 = 1 << 6;
    pub const THUMBREST: u64 = 1 << 7;
    pub const TRACKPAD: u64 = 1 << 8;
}

/// 扳机/握持模拟量转为布尔点击的默认阈值。
pub const ANALOG_CLICK_THRESHOLD: f32 = 0.5;

/// `aim` 位姿相对 `grip` 局部坐标系的向前偏移（5.5cm 沿 -Z 方向）。
pub const CONTROLLER_AIM_OFFSET_LOCAL: Posef = Posef {
    orientation: IDENTITY_QUAT,
    position: Vec3f {
        x: 0.0,
        y: 0.0,
        z: -0.055,
    },
};

pub const USER_HAND_LEFT: &str = "/user/hand/left";
pub const USER_HAND_RIGHT: &str = "/user/hand/right";
pub const USER_EYES_EXT: &str = "/user/eyes_ext";

pub const PROFILE_KHR_SIMPLE: &str = "/interaction_profiles/khr/simple_controller";
pub const PROFILE_PICO4: &str = "/interaction_profiles/bytedance/pico4_controller";
pub const PROFILE_PICO_NEO3: &str = "/interaction_profiles/bytedance/pico_neo3_controller";
pub const PROFILE_OCULUS_TOUCH: &str = "/interaction_profiles/oculus/touch_controller";
pub const PROFILE_VALVE_INDEX: &str = "/interaction_profiles/valve/index_controller";
pub const PROFILE_HTC_VIVE: &str = "/interaction_profiles/htc/vive_controller";
pub const PROFILE_MICROSOFT_MOTION: &str = "/interaction_profiles/microsoft/motion_controller";
pub const PROFILE_EXT_EYE_GAZE: &str = "/interaction_profiles/ext/eye_gaze_interaction";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HandSide {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TopLevelUser {
    LeftHand,
    RightHand,
    EyesExt,
}

impl TopLevelUser {
    pub const fn path_str(self) -> &'static str {
        match self {
            Self::LeftHand => USER_HAND_LEFT,
            Self::RightHand => USER_HAND_RIGHT,
            Self::EyesExt => USER_EYES_EXT,
        }
    }

    pub fn from_path_str(s: &str) -> Option<Self> {
        match s {
            USER_HAND_LEFT => Some(Self::LeftHand),
            USER_HAND_RIGHT => Some(Self::RightHand),
            USER_EYES_EXT => Some(Self::EyesExt),
            _ => None,
        }
    }

    pub const fn localized_name(self) -> &'static str {
        match self {
            Self::LeftHand => "Left Hand",
            Self::RightHand => "Right Hand",
            Self::EyesExt => "Eye Gaze",
        }
    }
}

/// 支持的全部 Interaction Profile（6 套主流手柄 Profile + PICO Neo 3 + 眼动追踪 Profile）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum InteractionProfileKind {
    Pico4Controller,
    PicoNeo3Controller,
    OculusTouch,
    ValveIndex,
    MicrosoftMotion,
    HtcVive,
    KhrSimple,
    ExtEyeGaze,
}

impl InteractionProfileKind {
    pub fn from_path_str(path: &str) -> Option<Self> {
        match path {
            PROFILE_PICO4 => Some(Self::Pico4Controller),
            PROFILE_PICO_NEO3 => Some(Self::PicoNeo3Controller),
            PROFILE_OCULUS_TOUCH => Some(Self::OculusTouch),
            PROFILE_VALVE_INDEX => Some(Self::ValveIndex),
            PROFILE_MICROSOFT_MOTION => Some(Self::MicrosoftMotion),
            PROFILE_HTC_VIVE => Some(Self::HtcVive),
            PROFILE_KHR_SIMPLE => Some(Self::KhrSimple),
            PROFILE_EXT_EYE_GAZE => Some(Self::ExtEyeGaze),
            _ => None,
        }
    }

    pub const fn path_str(self) -> &'static str {
        match self {
            Self::Pico4Controller => PROFILE_PICO4,
            Self::PicoNeo3Controller => PROFILE_PICO_NEO3,
            Self::OculusTouch => PROFILE_OCULUS_TOUCH,
            Self::ValveIndex => PROFILE_VALVE_INDEX,
            Self::MicrosoftMotion => PROFILE_MICROSOFT_MOTION,
            Self::HtcVive => PROFILE_HTC_VIVE,
            Self::KhrSimple => PROFILE_KHR_SIMPLE,
            Self::ExtEyeGaze => PROFILE_EXT_EYE_GAZE,
        }
    }

    pub const fn localized_name(self) -> &'static str {
        match self {
            Self::Pico4Controller => "PICO 4 Controller",
            Self::PicoNeo3Controller => "PICO Neo 3 Controller",
            Self::OculusTouch => "Oculus Touch Controller",
            Self::ValveIndex => "Valve Index Controller",
            Self::MicrosoftMotion => "Microsoft Motion Controller",
            Self::HtcVive => "HTC Vive Controller",
            Self::KhrSimple => "Khronos Simple Controller",
            Self::ExtEyeGaze => "Eye Gaze Interaction",
        }
    }

    /// 绑定到手部顶层路径时的优先级（数值越小越优先）。
    pub const fn hand_priority(self) -> Option<u8> {
        match self {
            Self::Pico4Controller => Some(0),
            Self::PicoNeo3Controller => Some(1),
            Self::OculusTouch => Some(2),
            Self::ValveIndex => Some(3),
            Self::MicrosoftMotion => Some(4),
            Self::HtcVive => Some(5),
            Self::KhrSimple => Some(6),
            Self::ExtEyeGaze => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnalogAxisKind {
    Trigger,
    Grip,
    ThumbstickX,
    ThumbstickY,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoseTarget {
    ControllerGrip(HandSide),
    ControllerAim(HandSide),
    EyeGaze,
}

/// 某条 OpenXR 绑定路径解析后的底层信号源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingSource {
    Boolean {
        side: HandSide,
        bit_mask: u64,
        touched: bool,
        fallback_analog: Option<AnalogAxisKind>,
    },
    Float {
        side: HandSide,
        axis: AnalogAxisKind,
        fallback_button_mask: u64,
    },
    Vector2 {
        side: HandSide,
    },
    Pose(PoseTarget),
    Haptic(HandSide),
}

impl BindingSource {
    pub fn is_compatible_with_action_type(self, action_type: ActionType) -> bool {
        match self {
            Self::Boolean { .. } => {
                action_type == ActionType::BOOLEAN_INPUT || action_type == ActionType::FLOAT_INPUT
            }
            Self::Float { .. } => {
                action_type == ActionType::FLOAT_INPUT || action_type == ActionType::BOOLEAN_INPUT
            }
            Self::Vector2 { .. } => action_type == ActionType::VECTOR2F_INPUT,
            Self::Pose(_) => action_type == ActionType::POSE_INPUT,
            Self::Haptic(_) => action_type == ActionType::VIBRATION_OUTPUT,
        }
    }

    pub const fn top_level_user(self) -> TopLevelUser {
        match self {
            Self::Boolean { side, .. }
            | Self::Float { side, .. }
            | Self::Vector2 { side }
            | Self::Pose(PoseTarget::ControllerGrip(side) | PoseTarget::ControllerAim(side))
            | Self::Haptic(side) => match side {
                HandSide::Left => TopLevelUser::LeftHand,
                HandSide::Right => TopLevelUser::RightHand,
            },
            Self::Pose(PoseTarget::EyeGaze) => TopLevelUser::EyesExt,
        }
    }
}

/// 按 Khronos OpenXR 1.0 Section 6.2 校验路径字符串合法性。
pub fn validate_xr_path_str(path: &str) -> Result<(), XrResult> {
    if path.is_empty() || path.len() >= MAX_PATH_LENGTH {
        return Err(XrResult::ERROR_PATH_FORMAT_INVALID);
    }
    let bytes = path.as_bytes();
    if bytes[0] != b'/' || bytes[bytes.len() - 1] == b'/' {
        return Err(XrResult::ERROR_PATH_FORMAT_INVALID);
    }
    for segment in path[1..].split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(XrResult::ERROR_PATH_FORMAT_INVALID);
        }
        if !segment.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        }) {
            return Err(XrResult::ERROR_PATH_FORMAT_INVALID);
        }
    }
    Ok(())
}

/// 校验 OpenXR Action/ActionSet 名称（遵循 Section 11.1，允许小写字母、数字、`-`、`_`、`.`）。
pub fn validate_xr_identifier(name: &str) -> Result<(), XrResult> {
    if name.is_empty() {
        return Err(XrResult::ERROR_NAME_INVALID);
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(XrResult::ERROR_NAME_INVALID);
    }
    Ok(())
}

/// 实例级双向 `XrPath` 驻留表。
#[derive(Debug, Default)]
pub struct PathTable {
    str_to_id: HashMap<String, u64>,
    id_to_str: HashMap<u64, String>,
    next_id: u64,
}

impl PathTable {
    pub fn intern(&mut self, s: &str) -> Result<Path, XrResult> {
        validate_xr_path_str(s)?;
        if let Some(&id) = self.str_to_id.get(s) {
            return Ok(Path::from_raw(id));
        }
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.str_to_id.insert(s.to_owned(), id);
        self.id_to_str.insert(id, s.to_owned());
        Ok(Path::from_raw(id))
    }

    pub fn lookup_str(&self, path: Path) -> Option<&str> {
        if path == Path::NULL {
            return None;
        }
        self.id_to_str.get(&path.into_raw()).map(String::as_str)
    }

    pub fn lookup_path(&self, s: &str) -> Option<Path> {
        self.str_to_id.get(s).copied().map(Path::from_raw)
    }
}

/// 按指定 Profile 严格解析绑定路径并返回其对应的底层输入/输出源。
pub fn resolve_profile_binding_path(
    profile: InteractionProfileKind,
    binding_path: &str,
) -> Option<(TopLevelUser, BindingSource)> {
    if profile == InteractionProfileKind::ExtEyeGaze {
        return if binding_path == "/user/eyes_ext/input/gaze_ext/pose" {
            Some((
                TopLevelUser::EyesExt,
                BindingSource::Pose(PoseTarget::EyeGaze),
            ))
        } else {
            None
        };
    }

    let (top_user, side, sub) = if let Some(rest) = binding_path.strip_prefix("/user/hand/left") {
        (TopLevelUser::LeftHand, HandSide::Left, rest)
    } else {
        let rest = binding_path.strip_prefix("/user/hand/right")?;
        (TopLevelUser::RightHand, HandSide::Right, rest)
    };

    let source = match profile {
        InteractionProfileKind::KhrSimple => resolve_khr_simple(side, sub),
        InteractionProfileKind::Pico4Controller | InteractionProfileKind::PicoNeo3Controller => {
            resolve_pico_controller(side, sub)
        }
        InteractionProfileKind::OculusTouch => resolve_oculus_touch(side, sub),
        InteractionProfileKind::ValveIndex => resolve_valve_index(side, sub),
        InteractionProfileKind::HtcVive => resolve_htc_vive(side, sub),
        InteractionProfileKind::MicrosoftMotion => resolve_microsoft_motion(side, sub),
        InteractionProfileKind::ExtEyeGaze => None,
    }?;

    Some((top_user, source))
}

fn resolve_common_pose_or_haptic(side: HandSide, sub: &str) -> Option<BindingSource> {
    match sub {
        "/input/grip/pose" => Some(BindingSource::Pose(PoseTarget::ControllerGrip(side))),
        "/input/aim/pose" => Some(BindingSource::Pose(PoseTarget::ControllerAim(side))),
        "/output/haptic" => Some(BindingSource::Haptic(side)),
        _ => None,
    }
}

fn resolve_khr_simple(side: HandSide, sub: &str) -> Option<BindingSource> {
    if let Some(common) = resolve_common_pose_or_haptic(side, sub) {
        return Some(common);
    }
    match sub {
        "/input/select/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRIGGER,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Trigger),
        }),
        "/input/menu/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::MENU,
            touched: false,
            fallback_analog: None,
        }),
        _ => None,
    }
}

fn resolve_pico_controller(side: HandSide, sub: &str) -> Option<BindingSource> {
    resolve_touch_style_controller(side, sub, true)
}

fn resolve_oculus_touch(side: HandSide, sub: &str) -> Option<BindingSource> {
    resolve_touch_style_controller(side, sub, false)
}

fn resolve_touch_style_controller(
    side: HandSide,
    sub: &str,
    is_pico: bool,
) -> Option<BindingSource> {
    if let Some(common) = resolve_common_pose_or_haptic(side, sub) {
        return Some(common);
    }
    match (side, sub) {
        (HandSide::Left, "/input/x/click") | (HandSide::Right, "/input/a/click") => {
            Some(BindingSource::Boolean {
                side,
                bit_mask: controller_buttons::A_OR_X,
                touched: false,
                fallback_analog: None,
            })
        }
        (HandSide::Left, "/input/x/touch") | (HandSide::Right, "/input/a/touch") => {
            Some(BindingSource::Boolean {
                side,
                bit_mask: controller_buttons::A_OR_X,
                touched: true,
                fallback_analog: None,
            })
        }
        (HandSide::Left, "/input/y/click") | (HandSide::Right, "/input/b/click") => {
            Some(BindingSource::Boolean {
                side,
                bit_mask: controller_buttons::B_OR_Y,
                touched: false,
                fallback_analog: None,
            })
        }
        (HandSide::Left, "/input/y/touch") | (HandSide::Right, "/input/b/touch") => {
            Some(BindingSource::Boolean {
                side,
                bit_mask: controller_buttons::B_OR_Y,
                touched: true,
                fallback_analog: None,
            })
        }
        (HandSide::Left, "/input/menu/click") => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::MENU,
            touched: false,
            fallback_analog: None,
        }),
        (s, "/input/system/click") if is_pico || s == HandSide::Right => {
            Some(BindingSource::Boolean {
                side,
                bit_mask: controller_buttons::SYSTEM,
                touched: false,
                fallback_analog: None,
            })
        }
        (_, "/input/squeeze/click") if is_pico => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::GRIP,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Grip),
        }),
        (_, "/input/squeeze/value") => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::Grip,
            fallback_button_mask: controller_buttons::GRIP,
        }),
        (_, "/input/trigger/click") if is_pico => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRIGGER,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Trigger),
        }),
        (_, "/input/trigger/value") => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::Trigger,
            fallback_button_mask: controller_buttons::TRIGGER,
        }),
        (_, "/input/trigger/touch") => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRIGGER,
            touched: true,
            fallback_analog: None,
        }),
        (_, "/input/thumbstick") => Some(BindingSource::Vector2 { side }),
        (_, "/input/thumbstick/x") => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickX,
            fallback_button_mask: 0,
        }),
        (_, "/input/thumbstick/y") => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickY,
            fallback_button_mask: 0,
        }),
        (_, "/input/thumbstick/click") => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::THUMBSTICK,
            touched: false,
            fallback_analog: None,
        }),
        (_, "/input/thumbstick/touch") => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::THUMBSTICK,
            touched: true,
            fallback_analog: None,
        }),
        (_, "/input/thumbrest/touch") => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::THUMBREST,
            touched: true,
            fallback_analog: None,
        }),
        _ => None,
    }
}

fn resolve_valve_index(side: HandSide, sub: &str) -> Option<BindingSource> {
    if let Some(common) = resolve_common_pose_or_haptic(side, sub) {
        return Some(common);
    }
    match sub {
        "/input/system/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::SYSTEM,
            touched: false,
            fallback_analog: None,
        }),
        "/input/system/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::SYSTEM,
            touched: true,
            fallback_analog: None,
        }),
        "/input/a/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::A_OR_X,
            touched: false,
            fallback_analog: None,
        }),
        "/input/a/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::A_OR_X,
            touched: true,
            fallback_analog: None,
        }),
        "/input/b/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::B_OR_Y,
            touched: false,
            fallback_analog: None,
        }),
        "/input/b/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::B_OR_Y,
            touched: true,
            fallback_analog: None,
        }),
        "/input/squeeze/value" | "/input/squeeze/force" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::Grip,
            fallback_button_mask: controller_buttons::GRIP,
        }),
        "/input/trigger/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRIGGER,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Trigger),
        }),
        "/input/trigger/value" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::Trigger,
            fallback_button_mask: controller_buttons::TRIGGER,
        }),
        "/input/trigger/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRIGGER,
            touched: true,
            fallback_analog: None,
        }),
        "/input/thumbstick" => Some(BindingSource::Vector2 { side }),
        "/input/thumbstick/x" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickX,
            fallback_button_mask: 0,
        }),
        "/input/thumbstick/y" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickY,
            fallback_button_mask: 0,
        }),
        "/input/thumbstick/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::THUMBSTICK,
            touched: false,
            fallback_analog: None,
        }),
        "/input/thumbstick/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::THUMBSTICK,
            touched: true,
            fallback_analog: None,
        }),
        "/input/trackpad" => Some(BindingSource::Vector2 { side }),
        "/input/trackpad/x" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickX,
            fallback_button_mask: 0,
        }),
        "/input/trackpad/y" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickY,
            fallback_button_mask: 0,
        }),
        "/input/trackpad/force" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRACKPAD,
            touched: false,
            fallback_analog: None,
        }),
        "/input/trackpad/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRACKPAD,
            touched: true,
            fallback_analog: None,
        }),
        _ => None,
    }
}

fn resolve_htc_vive(side: HandSide, sub: &str) -> Option<BindingSource> {
    if let Some(common) = resolve_common_pose_or_haptic(side, sub) {
        return Some(common);
    }
    match sub {
        "/input/system/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::SYSTEM,
            touched: false,
            fallback_analog: None,
        }),
        "/input/squeeze/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::GRIP,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Grip),
        }),
        "/input/menu/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::MENU,
            touched: false,
            fallback_analog: None,
        }),
        "/input/trigger/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRIGGER,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Trigger),
        }),
        "/input/trigger/value" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::Trigger,
            fallback_button_mask: controller_buttons::TRIGGER,
        }),
        "/input/trackpad" => Some(BindingSource::Vector2 { side }),
        "/input/trackpad/x" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickX,
            fallback_button_mask: 0,
        }),
        "/input/trackpad/y" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickY,
            fallback_button_mask: 0,
        }),
        "/input/trackpad/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRACKPAD | controller_buttons::THUMBSTICK,
            touched: false,
            fallback_analog: None,
        }),
        "/input/trackpad/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRACKPAD | controller_buttons::THUMBSTICK,
            touched: true,
            fallback_analog: None,
        }),
        _ => None,
    }
}

fn resolve_microsoft_motion(side: HandSide, sub: &str) -> Option<BindingSource> {
    if let Some(common) = resolve_common_pose_or_haptic(side, sub) {
        return Some(common);
    }
    match sub {
        "/input/menu/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::MENU,
            touched: false,
            fallback_analog: None,
        }),
        "/input/squeeze/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::GRIP,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Grip),
        }),
        "/input/trigger/value" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::Trigger,
            fallback_button_mask: controller_buttons::TRIGGER,
        }),
        "/input/thumbstick" => Some(BindingSource::Vector2 { side }),
        "/input/thumbstick/x" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickX,
            fallback_button_mask: 0,
        }),
        "/input/thumbstick/y" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickY,
            fallback_button_mask: 0,
        }),
        "/input/thumbstick/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::THUMBSTICK,
            touched: false,
            fallback_analog: None,
        }),
        "/input/trackpad" => Some(BindingSource::Vector2 { side }),
        "/input/trackpad/x" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickX,
            fallback_button_mask: 0,
        }),
        "/input/trackpad/y" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickY,
            fallback_button_mask: 0,
        }),
        "/input/trackpad/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRACKPAD,
            touched: false,
            fallback_analog: None,
        }),
        "/input/trackpad/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRACKPAD,
            touched: true,
            fallback_analog: None,
        }),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct ActionSetState {
    pub handle: ActionSet,
    pub name: String,
    pub localized_name: String,
    pub priority: u32,
    pub actions: Vec<Action>,
}

#[derive(Clone, Debug)]
pub struct ActionStateDef {
    pub handle: Action,
    pub action_set: ActionSet,
    pub name: String,
    pub localized_name: String,
    pub action_type: ActionType,
    pub subaction_paths: Vec<Path>,
}

#[derive(Clone, Debug)]
pub struct SuggestedBindingEntry {
    pub action: Action,
    pub binding_path: Path,
    pub binding_path_str: String,
    pub top_level_user: TopLevelUser,
    pub source: BindingSource,
}

#[derive(Clone, Copy, Debug)]
pub struct SyncedBoolState {
    pub current: bool,
    pub changed_since_last_sync: bool,
    pub last_change_time: Time,
    pub is_active: bool,
}

impl Default for SyncedBoolState {
    fn default() -> Self {
        Self {
            current: false,
            changed_since_last_sync: false,
            last_change_time: Time::from_nanos(0),
            is_active: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SyncedFloatState {
    pub current: f32,
    pub changed_since_last_sync: bool,
    pub last_change_time: Time,
    pub is_active: bool,
}

impl Default for SyncedFloatState {
    fn default() -> Self {
        Self {
            current: 0.0,
            changed_since_last_sync: false,
            last_change_time: Time::from_nanos(0),
            is_active: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SyncedVec2State {
    pub current: XrVector2f,
    pub changed_since_last_sync: bool,
    pub last_change_time: Time,
    pub is_active: bool,
}

impl Default for SyncedVec2State {
    fn default() -> Self {
        Self {
            current: XrVector2f { x: 0.0, y: 0.0 },
            changed_since_last_sync: false,
            last_change_time: Time::from_nanos(0),
            is_active: false,
        }
    }
}

/// 会话级已附加 ActionSet 的同步状态与活跃 Profile。
#[derive(Clone, Debug, Default)]
pub struct SessionInputState {
    pub attached_action_sets: Vec<ActionSet>,
    pub active_profiles: BTreeMap<TopLevelUser, InteractionProfileKind>,
    pub bool_states: HashMap<(u64, u64), SyncedBoolState>,
    pub float_states: HashMap<(u64, u64), SyncedFloatState>,
    pub vec2_states: HashMap<(u64, u64), SyncedVec2State>,
    pub pose_active: HashMap<(u64, u64), bool>,
}

impl SessionInputState {
    pub fn is_attached(&self) -> bool {
        !self.attached_action_sets.is_empty()
    }

    pub fn is_action_set_attached(&self, set: ActionSet) -> bool {
        self.attached_action_sets.contains(&set)
    }

    /// 根据已建议的 Profile 绑定，为每个顶层用户路径按优先级选定当前活跃 Interaction Profile。
    pub fn select_active_profiles(
        &mut self,
        suggested: &BTreeMap<InteractionProfileKind, Vec<SuggestedBindingEntry>>,
        actions: &HashMap<u64, ActionStateDef>,
    ) {
        self.active_profiles.clear();
        let attached_set: HashSet<u64> = self
            .attached_action_sets
            .iter()
            .map(|s| s.into_raw())
            .collect();

        for user in [
            TopLevelUser::LeftHand,
            TopLevelUser::RightHand,
            TopLevelUser::EyesExt,
        ] {
            let mut best: Option<(u8, InteractionProfileKind)> = None;
            for (&profile, bindings) in suggested {
                let has_relevant = bindings.iter().any(|b| {
                    b.top_level_user == user
                        && actions
                            .get(&b.action.into_raw())
                            .is_some_and(|def| attached_set.contains(&def.action_set.into_raw()))
                });
                if !has_relevant {
                    continue;
                }
                match user {
                    TopLevelUser::EyesExt => {
                        if profile == InteractionProfileKind::ExtEyeGaze {
                            best = Some((0, profile));
                        }
                    }
                    TopLevelUser::LeftHand | TopLevelUser::RightHand => {
                        if let Some(prio) = profile.hand_priority()
                            && best.is_none_or(|(best_prio, _)| prio < best_prio)
                        {
                            best = Some((prio, profile));
                        }
                    }
                }
            }
            if let Some((_, profile)) = best {
                self.active_profiles.insert(user, profile);
            }
        }
    }

    /// 查找某个 Action 在当前活跃 Profile 下匹配目标 `subaction_path` 的全部绑定。
    pub fn active_bindings_for_action<'a>(
        &self,
        action: Action,
        subaction_path: Path,
        paths: &PathTable,
        suggested: &'a BTreeMap<InteractionProfileKind, Vec<SuggestedBindingEntry>>,
    ) -> Vec<&'a SuggestedBindingEntry> {
        let filter_user = if subaction_path == Path::NULL {
            None
        } else {
            paths
                .lookup_str(subaction_path)
                .and_then(TopLevelUser::from_path_str)
        };

        let mut out = Vec::new();
        for (&user, &profile) in &self.active_profiles {
            if let Some(req_user) = filter_user
                && req_user != user
            {
                continue;
            }
            if let Some(entries) = suggested.get(&profile) {
                for entry in entries {
                    if entry.action == action && entry.top_level_user == user {
                        out.push(entry);
                    }
                }
            }
        }
        out
    }

    /// 针对 `xrSyncActions` 指定活跃 ActionSet（含可选 subaction 过滤），将最新 `PICOTRK2` 帧状态同步到各个 Action。
    pub fn sync_from_frame(
        &mut self,
        active_set_filters: &HashMap<u64, HashSet<u64>>,
        frame: Option<&PoseFrameData>,
        sync_time: MonotonicNs,
        paths: &PathTable,
        actions: &HashMap<u64, ActionStateDef>,
        suggested: &BTreeMap<InteractionProfileKind, Vec<SuggestedBindingEntry>>,
    ) {
        let xr_now = Time::from_nanos(sync_time.as_ns());

        for def in actions.values() {
            if !self.is_action_set_attached(def.action_set) {
                continue;
            }
            let active_subs_opt = active_set_filters.get(&def.action_set.into_raw());

            // 为 Path::NULL（聚合视图）以及每个声明的 subaction_path 分别计算同步状态。
            let mut query_paths = Vec::with_capacity(def.subaction_paths.len() + 1);
            query_paths.push(Path::NULL);
            query_paths.extend_from_slice(&def.subaction_paths);

            for sub_path in query_paths {
                let key = (def.handle.into_raw(), sub_path.into_raw());
                let bindings = match active_subs_opt {
                    None => Vec::new(),
                    Some(active_subs) => {
                        let all_active = active_subs.contains(&Path::NULL.into_raw());
                        if all_active {
                            self.active_bindings_for_action(def.handle, sub_path, paths, suggested)
                        } else if sub_path == Path::NULL {
                            self.active_bindings_for_action(
                                def.handle,
                                Path::NULL,
                                paths,
                                suggested,
                            )
                            .into_iter()
                            .filter(|b| {
                                paths
                                    .lookup_path(b.top_level_user.path_str())
                                    .is_some_and(|p| active_subs.contains(&p.into_raw()))
                            })
                            .collect()
                        } else if active_subs.contains(&sub_path.into_raw()) {
                            self.active_bindings_for_action(def.handle, sub_path, paths, suggested)
                        } else {
                            Vec::new()
                        }
                    }
                };

                match def.action_type {
                    ActionType::BOOLEAN_INPUT => {
                        let (is_active, val) = eval_bool_bindings(&bindings, frame);
                        let entry = self.bool_states.entry(key).or_default();
                        let changed = entry.current != val;
                        entry.current = val;
                        entry.changed_since_last_sync = changed;
                        if changed {
                            entry.last_change_time = xr_now;
                        }
                        entry.is_active = is_active;
                    }
                    ActionType::FLOAT_INPUT => {
                        let (is_active, val) = eval_float_bindings(&bindings, frame);
                        let entry = self.float_states.entry(key).or_default();
                        let changed = (entry.current - val).abs() > 1e-6;
                        entry.current = val;
                        entry.changed_since_last_sync = changed;
                        if changed {
                            entry.last_change_time = xr_now;
                        }
                        entry.is_active = is_active;
                    }
                    ActionType::VECTOR2F_INPUT => {
                        let (is_active, val) = eval_vec2_bindings(&bindings, frame);
                        let entry = self.vec2_states.entry(key).or_default();
                        let changed = (entry.current.x - val.x).abs() > 1e-6
                            || (entry.current.y - val.y).abs() > 1e-6;
                        entry.current = val;
                        entry.changed_since_last_sync = changed;
                        if changed {
                            entry.last_change_time = xr_now;
                        }
                        entry.is_active = is_active;
                    }
                    ActionType::POSE_INPUT => {
                        let is_active = eval_pose_active(&bindings, frame);
                        self.pose_active.insert(key, is_active);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn controller_for_side(frame: &PoseFrameData, side: HandSide) -> &ControllerInputState {
    match side {
        HandSide::Left => &frame.left_controller,
        HandSide::Right => &frame.right_controller,
    }
}

fn read_analog_axis(ctrl: &ControllerInputState, axis: AnalogAxisKind) -> f32 {
    match axis {
        AnalogAxisKind::Trigger => ctrl.trigger_value.clamp(0.0, 1.0),
        AnalogAxisKind::Grip => ctrl.grip_value.clamp(0.0, 1.0),
        AnalogAxisKind::ThumbstickX => ctrl.thumbstick.x.clamp(-1.0, 1.0),
        AnalogAxisKind::ThumbstickY => ctrl.thumbstick.y.clamp(-1.0, 1.0),
    }
}

fn eval_bool_bindings(
    bindings: &[&SuggestedBindingEntry],
    frame: Option<&PoseFrameData>,
) -> (bool, bool) {
    let Some(frame) = frame else {
        return (false, false);
    };
    let mut any_active = false;
    let mut combined = false;
    for b in bindings {
        match b.source {
            BindingSource::Boolean {
                side,
                bit_mask,
                touched,
                fallback_analog,
            } => {
                let ctrl = controller_for_side(frame, side);
                if ctrl.active == 0 {
                    continue;
                }
                any_active = true;
                let word = if touched {
                    ctrl.buttons_touched | ctrl.buttons_pressed
                } else {
                    ctrl.buttons_pressed
                };
                let mut pressed = (word & bit_mask) != 0;
                if !pressed
                    && !touched
                    && let Some(axis) = fallback_analog
                {
                    pressed = read_analog_axis(ctrl, axis) >= ANALOG_CLICK_THRESHOLD;
                }
                combined |= pressed;
            }
            BindingSource::Float {
                side,
                axis,
                fallback_button_mask,
            } => {
                let ctrl = controller_for_side(frame, side);
                if ctrl.active == 0 {
                    continue;
                }
                any_active = true;
                let pressed = read_analog_axis(ctrl, axis) >= ANALOG_CLICK_THRESHOLD
                    || (ctrl.buttons_pressed & fallback_button_mask) != 0;
                combined |= pressed;
            }
            _ => {}
        }
    }
    (any_active, combined)
}

fn eval_float_bindings(
    bindings: &[&SuggestedBindingEntry],
    frame: Option<&PoseFrameData>,
) -> (bool, f32) {
    let Some(frame) = frame else {
        return (false, 0.0);
    };
    let mut any_active = false;
    let mut best_val = 0.0f32;
    for b in bindings {
        match b.source {
            BindingSource::Float {
                side,
                axis,
                fallback_button_mask,
            } => {
                let ctrl = controller_for_side(frame, side);
                if ctrl.active == 0 {
                    continue;
                }
                any_active = true;
                let mut val = read_analog_axis(ctrl, axis);
                if val == 0.0
                    && fallback_button_mask != 0
                    && (ctrl.buttons_pressed & fallback_button_mask) != 0
                {
                    val = 1.0;
                }
                if val.abs() > best_val.abs() {
                    best_val = val;
                }
            }
            BindingSource::Boolean {
                side,
                bit_mask,
                touched,
                fallback_analog,
            } => {
                let ctrl = controller_for_side(frame, side);
                if ctrl.active == 0 {
                    continue;
                }
                any_active = true;
                let word = if touched {
                    ctrl.buttons_touched | ctrl.buttons_pressed
                } else {
                    ctrl.buttons_pressed
                };
                let val = if (word & bit_mask) != 0 {
                    1.0
                } else if !touched && let Some(axis) = fallback_analog {
                    read_analog_axis(ctrl, axis)
                } else {
                    0.0
                };
                if val.abs() > best_val.abs() {
                    best_val = val;
                }
            }
            _ => {}
        }
    }
    (any_active, best_val)
}

fn eval_vec2_bindings(
    bindings: &[&SuggestedBindingEntry],
    frame: Option<&PoseFrameData>,
) -> (bool, XrVector2f) {
    let Some(frame) = frame else {
        return (false, XrVector2f { x: 0.0, y: 0.0 });
    };
    let mut any_active = false;
    let mut best = XrVector2f { x: 0.0, y: 0.0 };
    let mut best_mag_sq = -1.0f32;
    for b in bindings {
        if let BindingSource::Vector2 { side } = b.source {
            let ctrl = controller_for_side(frame, side);
            if ctrl.active == 0 {
                continue;
            }
            any_active = true;
            let x = ctrl.thumbstick.x.clamp(-1.0, 1.0);
            let y = ctrl.thumbstick.y.clamp(-1.0, 1.0);
            let mag_sq = x * x + y * y;
            if mag_sq > best_mag_sq {
                best_mag_sq = mag_sq;
                best = XrVector2f { x, y };
            }
        }
    }
    (any_active, best)
}

fn eval_pose_active(bindings: &[&SuggestedBindingEntry], frame: Option<&PoseFrameData>) -> bool {
    let Some(frame) = frame else {
        return false;
    };
    bindings.iter().any(|b| match b.source {
        BindingSource::Pose(PoseTarget::ControllerGrip(side) | PoseTarget::ControllerAim(side)) => {
            controller_for_side(frame, side).active != 0
        }
        BindingSource::Pose(PoseTarget::EyeGaze) => frame.eye_gaze.active != 0,
        _ => false,
    })
}

/// 解析 Action Pose 空间在追踪世界系下的位姿（原生透传，不做未来外推；以及眼动采样时间，如适用）。
pub fn resolve_pose_target_in_world(
    target: PoseTarget,
    frame: &PoseFrameData,
    _target_time: MonotonicNs,
) -> (ResolvedSpaceState, Option<MonotonicNs>) {
    match target {
        PoseTarget::ControllerGrip(side) => {
            let ctrl = controller_for_side(frame, side);
            if ctrl.active == 0 {
                return (ResolvedSpaceState::untracked(), None);
            }
            (resolve_motion_pose(&ctrl.motion), None)
        }
        PoseTarget::ControllerAim(side) => {
            let ctrl = controller_for_side(frame, side);
            if ctrl.active == 0 {
                return (ResolvedSpaceState::untracked(), None);
            }
            let grip = resolve_motion_pose(&ctrl.motion);
            (apply_local_offset(grip, CONTROLLER_AIM_OFFSET_LOCAL), None)
        }
        PoseTarget::EyeGaze => {
            if frame.eye_gaze.active == 0 {
                return (ResolvedSpaceState::untracked(), None);
            }
            let motion = pico_ipc::shm::MotionPoseState {
                pose: frame.eye_gaze.pose,
                linear_velocity: Vec3f::default(),
                angular_velocity: Vec3f::default(),
                flags: crate::tracking::POSE_FLAGS_TRACKED,
            };
            (resolve_motion_pose(&motion), Some(frame.sample_time))
        }
    }
}

pub fn bool32(v: bool) -> Bool32 {
    Bool32::from_raw(u32::from(v))
}

#[cfg(test)]
mod tests {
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
