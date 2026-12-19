use std::mem::{align_of, size_of};
use std::ptr;
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU64};

use crate::time::MonotonicNs;

pub const TRACKING_SHM_MAGIC: [u8; 8] = *b"PICOTRK2";
pub const TRACKING_SHM_ABI_VERSION: u32 = 4;
pub const HAND_JOINT_COUNT: usize = 26;
pub const FACIAL_EXPRESSION_COUNT: usize = 52;

pub const OPTICAL_FLAG_FOV_VALID: u32 = 1 << 0;
pub const OPTICAL_FLAG_IPD_VALID: u32 = 1 << 1;
pub const OPTICAL_FLAG_VIEW_LOCATIONS_VALID: u32 = 1 << 2;
pub const OPTICAL_FLAG_FLOOR_HEIGHT_VALID: u32 = 1 << 3;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Quatf {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec3f {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec2f {
    pub x: f32,
    pub y: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Posef {
    pub orientation: Quatf,
    pub position: Vec3f,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MotionPoseState {
    pub pose: Posef,
    pub linear_velocity: Vec3f,
    pub angular_velocity: Vec3f,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ControllerInputState {
    pub motion: MotionPoseState,
    pub buttons_pressed: u64,
    pub buttons_touched: u64,
    pub thumbstick: Vec2f,
    pub trigger_value: f32,
    pub grip_value: f32,
    pub active: u8,
    pub _pad: [u8; 7],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HandJointSample {
    pub pose: Posef,
    pub radius: f32,
    pub flags: u32,
    /// 头显原生 `XrHandJointVelocityEXT.velocity_flags`（bit 0 = linear valid, bit 1 = angular valid）。
    pub velocity_flags: u32,
    pub linear_velocity: Vec3f,
    pub angular_velocity: Vec3f,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HandSkeletonState {
    pub joints: [HandJointSample; HAND_JOINT_COUNT],
    pub active: u8,
    pub _pad: [u8; 7],
}

impl Default for HandSkeletonState {
    fn default() -> Self {
        Self {
            joints: [HandJointSample::default(); HAND_JOINT_COUNT],
            active: 0,
            _pad: [0; 7],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EyeGazeState {
    pub pose: Posef,
    pub active: u8,
    pub _pad: [u8; 3],
}

/// 52 维面部表情追踪状态（权重严格按 PICO 官方非字母序 `BlendShapeIndex 0..51` 排列）。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FacialSimulationState {
    pub weights: [f32; FACIAL_EXPRESSION_COUNT],
    pub tracking_mode: u32,
    pub upper_face_valid: u8,
    pub lower_face_valid: u8,
    pub active: u8,
    pub _pad: u8,
}

impl Default for FacialSimulationState {
    fn default() -> Self {
        Self {
            weights: [0.0; FACIAL_EXPRESSION_COUNT],
            tracking_mode: 0,
            upper_face_valid: 0,
            lower_face_valid: 0,
            active: 0,
            _pad: 0,
        }
    }
}

/// 单眼 OpenXR `XrFovf` 弧度视场角（由头显 `FovChangedEvent` 原生弧度经合法视锥校验后直接写入）。
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EyeFovRad {
    pub angle_left: f32,
    pub angle_right: f32,
    pub angle_up: f32,
    pub angle_down: f32,
}

/// 动态光学与空间参考参数（独立 SeqLock 槽位，不触碰 90 Hz 位姿计数）。
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OpticalConfigData {
    pub left_fov: EyeFovRad,
    pub right_fov: EyeFovRad,
    pub left_view_pose: Posef,
    pub right_view_pose: Posef,
    pub ipd_meters: f32,
    pub floor_height_meters: f32,
    pub flags: u32,
    pub _pad: u32,
}

pub const OPTICAL_CONFIG_WORDS: usize = size_of::<OpticalConfigData>() / size_of::<u64>();

impl OpticalConfigData {
    pub(super) fn encode_words(&self) -> [u64; OPTICAL_CONFIG_WORDS] {
        let mut words = [0u64; OPTICAL_CONFIG_WORDS];
        // SAFETY: `OpticalConfigData` 为显式填充零隐式 padding 的 `#[repr(C, align(8))]` POD，
        // 尺寸严格等于 `[u64; OPTICAL_CONFIG_WORDS]`（下方编译期断言保证）。
        unsafe {
            ptr::copy_nonoverlapping(
                (self as *const Self).cast::<u8>(),
                words.as_mut_ptr().cast::<u8>(),
                size_of::<Self>(),
            );
        }
        words
    }

    pub(super) fn from_words(words: &[u64; OPTICAL_CONFIG_WORDS]) -> Self {
        let mut out = Self::default();
        // SAFETY: `words` 与 `OpticalConfigData` 均为 8 字节对齐且字节长度完全相等，
        // 全部字段为原始数值类型，任意位模式均合法。
        unsafe {
            ptr::copy_nonoverlapping(
                words.as_ptr().cast::<u8>(),
                (&raw mut out).cast::<u8>(),
                size_of::<Self>(),
            );
        }
        out
    }
}

#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PoseFrameData {
    /// 宿主机单调时钟（`CLOCK_MONOTONIC`）纳秒时间戳，供 OpenXR 预测外推。
    pub sample_time: MonotonicNs,
    pub hmd: MotionPoseState,
    pub left_controller: ControllerInputState,
    pub right_controller: ControllerInputState,
    pub left_hand: HandSkeletonState,
    pub right_hand: HandSkeletonState,
    pub eye_gaze: EyeGazeState,
    pub facial: FacialSimulationState,
    /// 头显侧原始 `CLOCK_MONOTONIC` 纳秒时间戳（供 VR 60B 视频包头原样回显）。
    pub headset_timestamp_ns: u64,
}

pub const POSE_FRAME_WORDS: usize = size_of::<PoseFrameData>() / size_of::<u64>();

impl PoseFrameData {
    pub(super) fn encode_words(&self) -> [u64; POSE_FRAME_WORDS] {
        let mut words = [0u64; POSE_FRAME_WORDS];
        // SAFETY: `PoseFrameData` 为显式填充零隐式 padding 的 `#[repr(C, align(8))]` POD，
        // 尺寸严格等于 `[u64; POSE_FRAME_WORDS]`（下方编译期断言保证）。
        unsafe {
            ptr::copy_nonoverlapping(
                (self as *const Self).cast::<u8>(),
                words.as_mut_ptr().cast::<u8>(),
                size_of::<Self>(),
            );
        }
        words
    }

    pub(super) fn from_words(words: &[u64; POSE_FRAME_WORDS]) -> Self {
        let mut out = Self::default();
        // SAFETY: `words` 与 `PoseFrameData` 均为 8 字节对齐且字节长度完全相等；
        // `PoseFrameData` 所有字段为原始数值类型（`i64`/`u64`/`u32`/`u8`/`f32`），任意位模式均合法。
        unsafe {
            ptr::copy_nonoverlapping(
                words.as_ptr().cast::<u8>(),
                (&raw mut out).cast::<u8>(),
                size_of::<Self>(),
            );
        }
        out
    }
}

/// 1Hz 低频更新的链路与设备电量原子区（与高频位姿槽物理隔离）。
#[repr(C)]
pub struct LinkTelemetryAtomics {
    pub session_gen: AtomicU64,
    pub ntp_offset_ns: AtomicI64,
    pub rtt_us: AtomicU64,
    pub display_period_ns: AtomicU64,
    pub hmd_battery_percent: AtomicU8,
    pub hmd_charging: AtomicU8,
    pub left_controller_battery_percent: AtomicU8,
    pub left_controller_charging: AtomicU8,
    pub right_controller_battery_percent: AtomicU8,
    pub right_controller_charging: AtomicU8,
    pub _pad: [AtomicU8; 2],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatteryTelemetryUpdate {
    pub hmd_percent: u8,
    pub hmd_charging: bool,
    pub left_controller_percent: u8,
    pub left_controller_charging: bool,
    pub right_controller_percent: u8,
    pub right_controller_charging: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkTelemetrySnapshot {
    pub session_gen: u64,
    pub ntp_offset_ns: i64,
    pub rtt_us: u64,
    pub display_period_ns: u64,
    pub battery: BatteryTelemetryUpdate,
    pub published_pose_count: u64,
}

/// 单个 Ping-Pong 位姿 SeqLock 槽位（逐 64 位原子词读写）。
#[repr(C)]
pub struct PoseShmSlot {
    pub seq: AtomicU64,
    pub words: [AtomicU64; POSE_FRAME_WORDS],
}

/// 动态光学与空间参数 SeqLock 槽位（逐 64 位原子词读写）。
#[repr(C)]
pub struct OpticalShmSlot {
    pub seq: AtomicU64,
    pub words: [AtomicU64; OPTICAL_CONFIG_WORDS],
}

#[repr(C)]
pub struct TrackingShmLayoutV2 {
    pub magic: [u8; 8],
    pub abi_version: u32,
    pub struct_size: u32,
    pub link: LinkTelemetryAtomics,
    pub published_pose_count: AtomicU64,
    pub active_pose_slot: AtomicU64,
    pub pose_slots: [PoseShmSlot; 2],
    pub optical: OpticalShmSlot,
}

// 编译期零隐式对齐填充（zero implicit padding）静态断言
const _: () = {
    assert!(size_of::<Quatf>() == 4 * size_of::<f32>());
    assert!(size_of::<Vec3f>() == 3 * size_of::<f32>());
    assert!(size_of::<Vec2f>() == 2 * size_of::<f32>());
    assert!(size_of::<Posef>() == size_of::<Quatf>() + size_of::<Vec3f>());
    assert!(
        size_of::<MotionPoseState>()
            == size_of::<Posef>() + size_of::<Vec3f>() + size_of::<Vec3f>() + size_of::<u32>()
    );
    assert!(
        size_of::<ControllerInputState>()
            == size_of::<MotionPoseState>()
                + size_of::<u64>()
                + size_of::<u64>()
                + size_of::<Vec2f>()
                + size_of::<f32>()
                + size_of::<f32>()
                + size_of::<u8>()
                + size_of::<[u8; 7]>()
    );
    assert!(
        size_of::<HandJointSample>()
            == size_of::<Posef>()
                + size_of::<f32>()
                + size_of::<u32>()
                + size_of::<u32>()
                + size_of::<Vec3f>()
                + size_of::<Vec3f>()
    );
    assert!(
        size_of::<HandSkeletonState>()
            == size_of::<[HandJointSample; HAND_JOINT_COUNT]>()
                + size_of::<u8>()
                + size_of::<[u8; 7]>()
    );
    assert!(
        size_of::<EyeGazeState>() == size_of::<Posef>() + size_of::<u8>() + size_of::<[u8; 3]>()
    );
    assert!(
        size_of::<FacialSimulationState>()
            == size_of::<[f32; FACIAL_EXPRESSION_COUNT]>() + size_of::<u32>() + size_of::<u8>() * 4
    );
    assert!(size_of::<EyeFovRad>() == 4 * size_of::<f32>());
    assert!(
        size_of::<OpticalConfigData>()
            == size_of::<EyeFovRad>() * 2
                + size_of::<Posef>() * 2
                + size_of::<f32>() * 2
                + size_of::<u32>() * 2
    );
    assert!(size_of::<OpticalConfigData>() == OPTICAL_CONFIG_WORDS * size_of::<u64>());
    assert!(align_of::<OpticalConfigData>() == 8);
    assert!(
        size_of::<PoseFrameData>()
            == size_of::<MonotonicNs>()
                + size_of::<MotionPoseState>()
                + size_of::<ControllerInputState>()
                + size_of::<ControllerInputState>()
                + size_of::<HandSkeletonState>()
                + size_of::<HandSkeletonState>()
                + size_of::<EyeGazeState>()
                + size_of::<FacialSimulationState>()
                + size_of::<u64>()
    );
    assert!(size_of::<PoseFrameData>() == POSE_FRAME_WORDS * size_of::<u64>());
    assert!(align_of::<PoseFrameData>() == 8);

    assert!(
        size_of::<LinkTelemetryAtomics>()
            == size_of::<AtomicU64>()
                + size_of::<AtomicI64>()
                + size_of::<AtomicU64>()
                + size_of::<AtomicU64>()
                + size_of::<AtomicU8>() * 6
                + size_of::<[AtomicU8; 2]>()
    );

    assert!(
        size_of::<PoseShmSlot>()
            == size_of::<AtomicU64>() + size_of::<[AtomicU64; POSE_FRAME_WORDS]>()
    );
    assert!(
        size_of::<OpticalShmSlot>()
            == size_of::<AtomicU64>() + size_of::<[AtomicU64; OPTICAL_CONFIG_WORDS]>()
    );

    assert!(
        size_of::<TrackingShmLayoutV2>()
            == size_of::<[u8; 8]>()
                + size_of::<u32>()
                + size_of::<u32>()
                + size_of::<LinkTelemetryAtomics>()
                + size_of::<AtomicU64>()
                + size_of::<AtomicU64>()
                + size_of::<[PoseShmSlot; 2]>()
                + size_of::<OpticalShmSlot>()
    );
};
