use std::collections::HashMap;

use openxr_sys::{ActionType, Bool32, MAX_PATH_LENGTH, Path, Result as XrResult};
use pico_ipc::shm::{Posef, Vec3f};

use crate::tracking::IDENTITY_QUAT;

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

pub fn bool32(v: bool) -> Bool32 {
    Bool32::from_raw(u32::from(v))
}
