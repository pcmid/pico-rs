//! 阶段 2 `0x20 0xC9` 会话控制轨分帧与 90 Hz 高频追踪、眼追、26 关节手势、
//! 52 维面捕、动态光学与 VSync 同步纯协议编解码。
//!
//! 关键陷阱隔离（严格对照 `docs/STAGE2_PROTOCOL_SPEC.md`）：
//! 1. `EyeTrackingDataKhr`（`tag 1 = position`, `tag 2 = orientation`，即世界/参考空间下的 3D 眼动射线位姿）
//!    与 `HandPosef`（`tag 1 = orientation`, `tag 2 = position`）使用物理独立的 Rust 结构体，杜绝编译期混用；
//! 2. `FacialSimulationDataEvent.expression_weights_52` 严格按 PICO 官方非字母序 `PicoBlendShapeIndex (0..51)` 定义；
//! 3. `FovChangedEvent` 线缆值本身即为头显 OpenXR `XrFovf` 弧度（radians），经 [`EyeFov::to_radians_fov`] 校验合法视锥范围后原样透传（严禁二次取 `atan`）；`EyeTrackingDataEvent.field_2004`（[`EyeGazeData2D`]）线缆值为头显按单眼视锥归一化后的 NDC `[-1.0, +1.0]`；
//! 4. `SyncManagerStatsEvent.estimated_refresh_hz` 为 `double` (`fixed64`, wire type 1)；
//! 5. `TrackedDevicePose` 完整解码头显原生 `linear (tag 7)`、`angular (tag 8)` 与 `location_flags (tag 9)`，
//!    `SingleHandData` 完整解码头显原生 `joint_velocities (tag 3)`，供 PC 侧直接透传硬件速度而不做数值差分。

use bytes::{BufMut, Bytes, BytesMut};
use prost::Message;

use crate::error::ProtocolError;
use crate::frame::encode_mux_frame_bytes;
use crate::messages::{ChangeConfigEvent, EventMessage};

/// 动态协商 `ControlTrack` 双向载荷强制前置的 2 字节大端 Notify 头 `0x2000 | 201`。
pub const SESSION_CONTROL_NOTIFY_PREFIX: [u8; 2] = [0x20, 0xC9];

/// `HandJointLocationsEvent` 单手固定关节数（与 OpenXR `XrHandJointEXT 0..25` 100% 对齐）。
pub const HAND_JOINT_COUNT: usize = 26;

/// `FacialSimulationDataEvent` 52 维面部表情数组长度（PICO 官方非字母序 `BlendShapeIndex`）。
pub const PICO_BLEND_SHAPE_COUNT: usize = 52;

/// `FacialSimulationDataEvent` 20 维语音口型 Viseme 数组长度（全局索引 `52..71`）。
pub const PICO_VISEME_COUNT: usize = 20;

/// 眼动追踪单眼状态掩码实测值。
pub const EYE_STATUS_FULL_TRACKED: u32 = 0x09A4;
pub const EYE_STATUS_PARTIAL: u32 = 0x01A4;
pub const EYE_STATUS_CLOSED_OR_LOST: u32 = 0x0004;
pub const EYE_COMBINED_TRACKED: u32 = 0x0603;

/// `HandAimState.aim_status_flags` 实测位掩码。
pub const HAND_AIM_STATUS_COMPUTED_VALID: u32 = 0x03;
pub const HAND_AIM_STATUS_INDEX_PINCHING: u32 = 0x04;

/// `DevicePoseEvent` / `ViewLocationsEvent` 中 `TrackedDevicePose.device_type` 实测枚举。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum TrackedDeviceType {
    Unknown = 0,
    HmdPrimary = 1,
    Controller = 2,
    EyeView = 3,
    HmdPredicted = 4,
}

impl TrackedDeviceType {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Unknown),
            1 => Some(Self::HmdPrimary),
            2 => Some(Self::Controller),
            3 => Some(Self::EyeView),
            4 => Some(Self::HmdPredicted),
            _ => None,
        }
    }
}

/// PICO 官方非字母序 52 维面部表情 `BlendShapeIndex`（严禁套用 Apple ARKit 字母表顺序）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum PicoBlendShapeIndex {
    EyeLookDownL = 0,
    NoseSneerL = 1,
    EyeLookInL = 2,
    BrowInnerUp = 3,
    BrowDownR = 4,
    MouthClose = 5,
    MouthLowerDownR = 6,
    JawOpen = 7,
    MouthUpperUpR = 8,
    MouthShrugUpper = 9,
    MouthFunnel = 10,
    EyeLookInR = 11,
    EyeLookDownR = 12,
    NoseSneerR = 13,
    MouthRollUpper = 14,
    JawRight = 15,
    BrowDownL = 16,
    MouthShrugLower = 17,
    MouthRollLower = 18,
    MouthSmileL = 19,
    MouthPressL = 20,
    MouthSmileR = 21,
    MouthPressR = 22,
    MouthDimpleR = 23,
    MouthLeft = 24,
    JawForward = 25,
    EyeSquintL = 26,
    MouthFrownL = 27,
    EyeBlinkL = 28,
    CheekSquintL = 29,
    BrowOuterUpL = 30,
    EyeLookUpL = 31,
    JawLeft = 32,
    MouthStretchL = 33,
    MouthPucker = 34,
    EyeLookUpR = 35,
    BrowOuterUpR = 36,
    CheekSquintR = 37,
    EyeBlinkR = 38,
    MouthUpperUpL = 39,
    MouthFrownR = 40,
    EyeSquintR = 41,
    MouthStretchR = 42,
    CheekPuff = 43,
    EyeLookOutL = 44,
    EyeLookOutR = 45,
    EyeWideR = 46,
    EyeWideL = 47,
    MouthRight = 48,
    MouthDimpleL = 49,
    MouthLowerDownL = 50,
    TongueOut = 51,
}

impl PicoBlendShapeIndex {
    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn name(self) -> &'static str {
        PICO_BLEND_SHAPE_NAMES[self as usize]
    }
}

pub const PICO_BLEND_SHAPE_NAMES: [&str; PICO_BLEND_SHAPE_COUNT] = [
    "EyeLookDown_L",
    "NoseSneer_L",
    "EyeLookIn_L",
    "BrowInnerUp",
    "BrowDown_R",
    "MouthClose",
    "MouthLowerDown_R",
    "JawOpen",
    "MouthUpperUp_R",
    "MouthShrugUpper",
    "MouthFunnel",
    "EyeLookIn_R",
    "EyeLookDown_R",
    "NoseSneer_R",
    "MouthRollUpper",
    "JawRight",
    "BrowDown_L",
    "MouthShrugLower",
    "MouthRollLower",
    "MouthSmile_L",
    "MouthPress_L",
    "MouthSmile_R",
    "MouthPress_R",
    "MouthDimple_R",
    "MouthLeft",
    "JawForward",
    "EyeSquint_L",
    "MouthFrown_L",
    "EyeBlink_L",
    "CheekSquint_L",
    "BrowOuterUp_L",
    "EyeLookUp_L",
    "JawLeft",
    "MouthStretch_L",
    "MouthPucker",
    "EyeLookUp_R",
    "BrowOuterUp_R",
    "CheekSquint_R",
    "EyeBlink_R",
    "MouthUpperUp_L",
    "MouthFrown_R",
    "EyeSquint_R",
    "MouthStretch_R",
    "CheekPuff",
    "EyeLookOut_L",
    "EyeLookOut_R",
    "EyeWide_R",
    "EyeWide_L",
    "MouthRight",
    "MouthDimple_L",
    "MouthLowerDown_L",
    "TongueOut",
];

pub const PICO_VISEME_NAMES: [&str; PICO_VISEME_COUNT] = [
    "PP", "CH", "o", "O", "I", "u", "RR", "XX", "aa", "i", "FF", "U", "TH", "kk", "SS", "e", "DD",
    "E", "nn", "sil",
];

// =============================================================================
// 基础几何与位姿子消息（严格物理区分 EyeTrackingDataKhr 与 HandPosef）
// =============================================================================

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct WireVec3f {
    #[prost(float, tag = "1")]
    pub x: f32,
    #[prost(float, tag = "2")]
    pub y: f32,
    #[prost(float, tag = "3")]
    pub z: f32,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct WireVec2f {
    #[prost(float, tag = "1")]
    pub u: f32,
    #[prost(float, tag = "2")]
    pub v: f32,
}

/// 全协议统一的单位四元数排列 `(qx, qy, qz, qw)`。
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct WireQuatf {
    #[prost(float, tag = "1")]
    pub qx: f32,
    #[prost(float, tag = "2")]
    pub qy: f32,
    #[prost(float, tag = "3")]
    pub qz: f32,
    #[prost(float, tag = "4")]
    pub qw: f32,
}

/// `EyeTrackingDataEvent.field_1002`（`EyeTrackingDataKHR`）：头显本地 `xrLocateSpace(eye_gaze_space, local_space)`
/// 已直接解算好的世界系 3D 眼动视线位姿，线缆顺序为 **`tag 1 = position`, `tag 2 = rotation`**。
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct EyeTrackingDataKhr {
    #[prost(message, optional, tag = "1")]
    pub position_m: Option<WireVec3f>,
    #[prost(message, optional, tag = "2")]
    pub orientation_xyzw: Option<WireQuatf>,
}

/// `HandJointLocationsEvent` 专用位姿：**`tag 1 = orientation`, `tag 2 = position`**（与 `EyeTrackingDataKhr` 相反！）。
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct HandPosef {
    #[prost(message, optional, tag = "1")]
    pub orientation_xyzw: Option<WireQuatf>,
    #[prost(message, optional, tag = "2")]
    pub position_m: Option<WireVec3f>,
}

/// `DevicePose.linear (tag 7)` 与 `DevicePose.angular (tag 8)` 携带的头显原生运动学速度/加速度。
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct WireMotionParam {
    #[prost(message, optional, tag = "1")]
    pub velocity: Option<WireVec3f>,
    #[prost(message, optional, tag = "2")]
    pub acceleration: Option<WireVec3f>,
}

// =============================================================================
// 90 Hz 高频追踪、眼追、26 关节手势、52 维面捕、光学与同步事件
// =============================================================================

#[derive(Clone, PartialEq, prost::Message)]
pub struct TrackedDevicePose {
    #[prost(int32, tag = "1")]
    pub device_type: i32,
    #[prost(int32, tag = "2")]
    pub sub_index: i32,
    #[prost(bool, tag = "3")]
    pub is_valid: bool,
    #[prost(uint64, tag = "4")]
    pub timestamp_ns: u64,
    #[prost(message, optional, tag = "5")]
    pub position_m: Option<WireVec3f>,
    #[prost(message, optional, tag = "6")]
    pub orientation_xyzw: Option<WireQuatf>,
    #[prost(message, optional, tag = "7")]
    pub linear: Option<WireMotionParam>,
    #[prost(message, optional, tag = "8")]
    pub angular: Option<WireMotionParam>,
    #[prost(uint64, tag = "9")]
    pub location_flags: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DevicePoseEvent {
    #[prost(message, repeated, tag = "1")]
    pub poses: Vec<TrackedDevicePose>,
}

/// 头显按单眼 `XrView.fov` 归一化后的 2D 眼动注视点 NDC 坐标（`[-1.0, +1.0]`，`+x` 向右，`+y` 向上）。
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct EyeGazeData2D {
    #[prost(float, tag = "1")]
    pub left_gaze_x: f32,
    #[prost(float, tag = "2")]
    pub left_gaze_y: f32,
    #[prost(float, tag = "3")]
    pub right_gaze_x: f32,
    #[prost(float, tag = "4")]
    pub right_gaze_y: f32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct BinocularGazeData {
    #[prost(uint32, tag = "1")]
    pub left_eye_status_mask: u32,
    #[prost(uint32, tag = "2")]
    pub right_eye_status_mask: u32,
    #[prost(uint32, tag = "3")]
    pub combined_status_mask: u32,
    #[prost(message, optional, tag = "4")]
    pub left_gaze_origin_m: Option<WireVec3f>,
    #[prost(message, optional, tag = "5")]
    pub right_gaze_origin_m: Option<WireVec3f>,
    #[prost(message, optional, tag = "6")]
    pub combined_gaze_origin_m: Option<WireVec3f>,
    #[prost(message, optional, tag = "7")]
    pub left_gaze_dir: Option<WireVec3f>,
    #[prost(message, optional, tag = "8")]
    pub right_gaze_dir: Option<WireVec3f>,
    #[prost(message, optional, tag = "9")]
    pub combined_gaze_dir: Option<WireVec3f>,
    #[prost(float, tag = "10")]
    pub left_eye_openness: f32,
    #[prost(float, tag = "11")]
    pub right_eye_openness: f32,
    #[prost(float, tag = "12")]
    pub left_pupil_diameter_mm: f32,
    #[prost(float, tag = "13")]
    pub right_pupil_diameter_mm: f32,
    #[prost(bytes = "vec", tag = "14")]
    pub reserved_14: Vec<u8>,
    #[prost(bytes = "vec", tag = "15")]
    pub reserved_15: Vec<u8>,
    #[prost(message, optional, tag = "16")]
    pub legacy_lhs_gaze_dir: Option<WireVec3f>,
    #[prost(bool, tag = "17")]
    pub legacy_gaze_valid: bool,
    #[prost(message, optional, tag = "18")]
    pub left_pupil_sensor_uv: Option<WireVec2f>,
    #[prost(message, optional, tag = "19")]
    pub right_pupil_sensor_uv: Option<WireVec2f>,
}

impl BinocularGazeData {
    /// 返回经 `is_finite()` 过滤的左眼瞳孔直径（毫米），屏蔽实测偶发的 IEEE-754 `NaN`。
    pub fn finite_left_pupil_diameter_mm(&self) -> Option<f32> {
        self.left_pupil_diameter_mm
            .is_finite()
            .then_some(self.left_pupil_diameter_mm)
    }

    /// 返回经 `is_finite()` 过滤的右眼瞳孔直径（毫米），屏蔽实测偶发的 IEEE-754 `NaN`。
    pub fn finite_right_pupil_diameter_mm(&self) -> Option<f32> {
        self.right_pupil_diameter_mm
            .is_finite()
            .then_some(self.right_pupil_diameter_mm)
    }
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct EyeTrackingDataEvent {
    #[prost(uint64, tag = "1")]
    pub timestamp_ns: u64,
    #[prost(bool, tag = "1001")]
    pub et_khr_available: bool,
    #[prost(message, optional, tag = "1002")]
    pub et_khr: Option<EyeTrackingDataKhr>,
    #[prost(bool, tag = "2001")]
    pub eye_tracking_active: bool,
    #[prost(message, optional, tag = "2003")]
    pub binocular_gaze_data: Option<BinocularGazeData>,
    #[prost(message, optional, tag = "2004")]
    pub eye_gaze_2d: Option<EyeGazeData2D>,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct HandJoint {
    #[prost(uint32, tag = "1")]
    pub location_flags: u32,
    #[prost(message, optional, tag = "2")]
    pub pose: Option<HandPosef>,
    #[prost(float, tag = "3")]
    pub radius_m: f32,
}

/// 头显原生 `XrHandJointVelocityEXT` 关节速度条目（`HandJointLocations.tag 3`）。
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct HandJointVelocity {
    #[prost(uint64, tag = "1")]
    pub velocity_flags: u64,
    #[prost(message, optional, tag = "2")]
    pub linear_velocity: Option<WireVec3f>,
    #[prost(message, optional, tag = "3")]
    pub angular_velocity: Option<WireVec3f>,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct HandAimState {
    #[prost(uint32, tag = "1")]
    pub aim_status_flags: u32,
    #[prost(message, optional, tag = "2")]
    pub aim_pose: Option<HandPosef>,
    #[prost(float, tag = "4")]
    pub index_pinch_strength: f32,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct HandInteractionAction {
    #[prost(bool, tag = "1")]
    pub is_valid: bool,
    #[prost(bool, tag = "2")]
    pub is_tracked: bool,
    #[prost(bool, tag = "3")]
    pub is_ready: bool,
    #[prost(float, tag = "4")]
    pub analog_value: f32,
    #[prost(message, optional, tag = "5")]
    pub pose: Option<HandPosef>,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct HandInteractionState {
    #[prost(message, optional, tag = "1")]
    pub pinch_aim: Option<HandInteractionAction>,
    #[prost(message, optional, tag = "2")]
    pub poke: Option<HandInteractionAction>,
    #[prost(message, optional, tag = "3")]
    pub pinch_value: Option<HandInteractionAction>,
    #[prost(message, optional, tag = "4")]
    pub grasp_value: Option<HandInteractionAction>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SingleHandData {
    #[prost(uint32, tag = "1")]
    pub is_active: u32,
    #[prost(message, repeated, tag = "2")]
    pub joint_locations: Vec<HandJoint>,
    #[prost(message, repeated, tag = "3")]
    pub joint_velocities: Vec<HandJointVelocity>,
    #[prost(message, optional, tag = "4")]
    pub aim_state: Option<HandAimState>,
    #[prost(message, optional, tag = "5")]
    pub interaction_state: Option<HandInteractionState>,
    /// `1 = 左手`, `2 = 右手`。
    #[prost(uint32, tag = "1001")]
    pub hand_id: u32,
    #[prost(uint64, tag = "1002")]
    pub timestamp_ns: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct HandJointLocationsEvent {
    #[prost(message, repeated, tag = "1")]
    pub hands: Vec<SingleHandData>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct FacialSimulationDataEvent {
    #[prost(uint32, tag = "1")]
    pub tracking_mode: u32,
    #[prost(uint32, tag = "2")]
    pub upper_face_valid: u32,
    #[prost(uint32, tag = "3")]
    pub lower_face_valid: u32,
    /// Packed `float32 LE × 52`（严格按 PICO 非字母序 `PicoBlendShapeIndex 0..51`）。
    #[prost(float, repeated, packed = "true", tag = "4")]
    pub expression_weights_52: Vec<f32>,
    /// Packed `float32 LE × 20`（语音口型 Viseme，全局索引 `52..71`；纯视觉 `mode=1` 下应忽略）。
    #[prost(float, repeated, packed = "true", tag = "5")]
    pub lipsync_viseme_weights_20: Vec<f32>,
    #[prost(uint64, tag = "1001")]
    pub timestamp_ns: u64,
}

/// 单眼 OpenXR `XrFovf` 弧度视场角（线缆直接携带弧度 radians，严禁二次执行 `atan`）。
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct EyeFov {
    /// `1 = 左眼`, `2 = 右眼`。
    #[prost(int32, tag = "1")]
    pub eye_id: i32,
    #[prost(float, tag = "2")]
    pub angle_left: f32,
    #[prost(float, tag = "3")]
    pub angle_right: f32,
    #[prost(float, tag = "4")]
    pub angle_up: f32,
    #[prost(float, tag = "5")]
    pub angle_down: f32,
}

impl EyeFov {
    /// 校验线缆单眼视场角弧度 `[angle_left, angle_right, angle_up, angle_down]` 满足有限性、
    /// 平面透视投影合法开区间 `(-pi/2, +pi/2)` 及 `angle_left < angle_right && angle_down < angle_up`，
    /// 并原样返回 OpenXR `XrFovf` 弧度。
    pub fn to_radians_fov(&self) -> Option<[f32; 4]> {
        const MAX_HALF_FOV_RAD: f32 = core::f32::consts::FRAC_PI_2;
        if !self.angle_left.is_finite()
            || !self.angle_right.is_finite()
            || !self.angle_up.is_finite()
            || !self.angle_down.is_finite()
        {
            return None;
        }
        if self.angle_left.abs() >= MAX_HALF_FOV_RAD
            || self.angle_right.abs() >= MAX_HALF_FOV_RAD
            || self.angle_up.abs() >= MAX_HALF_FOV_RAD
            || self.angle_down.abs() >= MAX_HALF_FOV_RAD
        {
            return None;
        }
        if self.angle_left >= self.angle_right || self.angle_down >= self.angle_up {
            return None;
        }
        Some([
            self.angle_left,
            self.angle_right,
            self.angle_up,
            self.angle_down,
        ])
    }
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct FovChangedEvent {
    #[prost(message, repeated, tag = "1")]
    pub eye_fovs: Vec<EyeFov>,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct IpdChangedEvent {
    #[prost(float, tag = "1")]
    pub ipd_meters: f32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ViewLocationsEvent {
    #[prost(message, repeated, tag = "1")]
    pub views: Vec<TrackedDevicePose>,
    #[prost(uint64, tag = "2")]
    pub event_timestamp_ns: u64,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct UpdateLocalSpaceHeightEvent {
    #[prost(float, tag = "1")]
    pub floor_height_meters: f32,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct SyncManagerStatsEvent {
    #[prost(uint64, tag = "1")]
    pub hmd_vsync_timestamp_ns: u64,
    /// `fixed64` (`double` LE，wire type 1)：头显 `SyncManager` 接收并呈现视频帧的滑窗平均帧率 `avg_fps`
    /// （满帧稳态约 `~90.0`，PC 掉帧或空载时随实际收帧率跌至 `1~60`，**并非头显屏幕物理刷新率**，不可用于改写 VSync 周期）。
    #[prost(double, tag = "2")]
    pub estimated_refresh_hz: f64,
    #[prost(uint64, tag = "3")]
    pub vsync_phase_or_interval_ns: u64,
}

/// 仅保留阶段 2 实测已知字段 `2: controller_id`（`1 = 左手柄`, `2 = 右手柄`）。
/// 未开机手柄的按键掩码、摇杆与扳机扩展 tag 尚未实测，由 `prost` 前向兼容安全跳过。
#[derive(Clone, Copy, PartialEq, Eq, prost::Message)]
pub struct ControllerButtonEvent {
    #[prost(uint32, tag = "2")]
    pub controller_id: u32,
}

// =============================================================================
// `0x20 0xC9` 会话控制与高频追踪统一信封编解码
// =============================================================================

#[derive(Clone, Debug, PartialEq)]
pub enum SessionControlEvent {
    ChangeConfig(ChangeConfigEvent),
    DevicePose(DevicePoseEvent),
    EyeTrackingData(Box<EyeTrackingDataEvent>),
    HandJointLocations(HandJointLocationsEvent),
    FacialSimulationData(FacialSimulationDataEvent),
    FovChanged(FovChangedEvent),
    IpdChanged(IpdChangedEvent),
    ViewLocations(ViewLocationsEvent),
    UpdateLocalSpaceHeight(UpdateLocalSpaceHeightEvent),
    SyncManagerStats(SyncManagerStatsEvent),
    ControllerButton(ControllerButtonEvent),
    /// 前向兼容：收到未知 `0x20 0xC9` 事件名时不中断 90 Hz 高频流。
    Unknown {
        event_type: String,
        raw_contents: Vec<u8>,
    },
}

impl SessionControlEvent {
    pub fn event_name(&self) -> &str {
        match self {
            Self::ChangeConfig(_) => "ChangeConfigEvent",
            Self::DevicePose(_) => "DevicePoseEvent",
            Self::EyeTrackingData(_) => "EyeTrackingDataEvent",
            Self::HandJointLocations(_) => "HandJointLocationsEvent",
            Self::FacialSimulationData(_) => "FacialSimulationDataEvent",
            Self::FovChanged(_) => "FovChangedEvent",
            Self::IpdChanged(_) => "IpdChangedEvent",
            Self::ViewLocations(_) => "ViewLocationsEvent",
            Self::UpdateLocalSpaceHeight(_) => "UpdateLocalSpaceHeightEvent",
            Self::SyncManagerStats(_) => "SyncManagerStatsEvent",
            Self::ControllerButton(_) => "ControllerButtonEvent",
            Self::Unknown { event_type, .. } => event_type.as_str(),
        }
    }
}

/// 将会话控制/高频追踪事件编码为 `[0x20, 0xC9][EventMessage Protobuf]` 载荷。
pub fn encode_session_control_event(event: &SessionControlEvent) -> Bytes {
    let contents = match event {
        SessionControlEvent::ChangeConfig(m) => m.encode_to_vec(),
        SessionControlEvent::DevicePose(m) => m.encode_to_vec(),
        SessionControlEvent::EyeTrackingData(m) => m.encode_to_vec(),
        SessionControlEvent::HandJointLocations(m) => m.encode_to_vec(),
        SessionControlEvent::FacialSimulationData(m) => m.encode_to_vec(),
        SessionControlEvent::FovChanged(m) => m.encode_to_vec(),
        SessionControlEvent::IpdChanged(m) => m.encode_to_vec(),
        SessionControlEvent::ViewLocations(m) => m.encode_to_vec(),
        SessionControlEvent::UpdateLocalSpaceHeight(m) => m.encode_to_vec(),
        SessionControlEvent::SyncManagerStats(m) => m.encode_to_vec(),
        SessionControlEvent::ControllerButton(m) => m.encode_to_vec(),
        SessionControlEvent::Unknown { raw_contents, .. } => raw_contents.clone(),
    };
    let outer = EventMessage {
        event_type: event.event_name().to_owned(),
        contents,
    };
    let encoded_outer = outer.encode_to_vec();
    let mut out = BytesMut::with_capacity(2 + encoded_outer.len());
    out.put_slice(&SESSION_CONTROL_NOTIFY_PREFIX);
    out.put_slice(&encoded_outer);
    out.freeze()
}

pub fn encode_session_control_mux_frame(
    channel: u8,
    event: &SessionControlEvent,
) -> Result<Bytes, ProtocolError> {
    let payload = encode_session_control_event(event);
    encode_mux_frame_bytes(channel, &payload)
}

/// 解码 `[0x20, 0xC9][EventMessage Protobuf]` 会话控制/高频追踪载荷。
pub fn decode_session_control_event(raw: &[u8]) -> Result<SessionControlEvent, ProtocolError> {
    if raw.len() < 2 {
        return Err(ProtocolError::InvalidSessionControlFrame(
            "payload shorter than 2-byte 0x20C9 prefix",
        ));
    }
    if raw[0..2] != SESSION_CONTROL_NOTIFY_PREFIX {
        return Err(ProtocolError::InvalidSessionControlFrame(
            "missing mandatory 0x20 0xC9 prefix",
        ));
    }
    let outer = EventMessage::decode(&raw[2..])?;
    let body = outer.contents.as_slice();
    let parsed = match outer.event_type.as_str() {
        "ChangeConfigEvent" => SessionControlEvent::ChangeConfig(ChangeConfigEvent::decode(body)?),
        "DevicePoseEvent" => SessionControlEvent::DevicePose(DevicePoseEvent::decode(body)?),
        "EyeTrackingDataEvent" => {
            SessionControlEvent::EyeTrackingData(Box::new(EyeTrackingDataEvent::decode(body)?))
        }
        "HandJointLocationsEvent" => {
            SessionControlEvent::HandJointLocations(HandJointLocationsEvent::decode(body)?)
        }
        "FacialSimulationDataEvent" => {
            SessionControlEvent::FacialSimulationData(FacialSimulationDataEvent::decode(body)?)
        }
        "FovChangedEvent" => SessionControlEvent::FovChanged(FovChangedEvent::decode(body)?),
        "IpdChangedEvent" => SessionControlEvent::IpdChanged(IpdChangedEvent::decode(body)?),
        "ViewLocationsEvent" => {
            SessionControlEvent::ViewLocations(ViewLocationsEvent::decode(body)?)
        }
        "UpdateLocalSpaceHeightEvent" => {
            SessionControlEvent::UpdateLocalSpaceHeight(UpdateLocalSpaceHeightEvent::decode(body)?)
        }
        "SyncManagerStatsEvent" => {
            SessionControlEvent::SyncManagerStats(SyncManagerStatsEvent::decode(body)?)
        }
        "ControllerButtonEvent" => {
            SessionControlEvent::ControllerButton(ControllerButtonEvent::decode(body)?)
        }
        other => SessionControlEvent::Unknown {
            event_type: other.to_owned(),
            raw_contents: outer.contents,
        },
    };
    Ok(parsed)
}
