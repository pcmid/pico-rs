//! `PICOTRK2`（`abi_version = 3`）物理分槽追踪与动态光学共享内存。
//!
//! - 1Hz 链路与电量原子区 [`LinkTelemetryAtomics`]、90/120Hz 双缓冲位姿槽 [`PoseShmSlot`] 与
//!   动态光学参数槽 [`OpticalShmSlot`] 物理隔离；
//! - `PoseShmSlot` / `OpticalShmSlot` 均使用逐词 `AtomicU64` SeqLock 存取，杜绝跨进程共享内存非原子引用 UB；
//! - 全部 `#[repr(C)]` 结构通过编译期 `const` 断言确保零隐式对齐填充（zero implicit padding）；
//! - `memfd` 创建后施加尺寸封存（`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`），并通过
//!   `/proc/self/fd/{fd}` 以 `O_RDONLY | O_CLOEXEC` 重新打开只读句柄导出给客户端。

use std::ffi::CString;
use std::mem::{align_of, size_of};
use std::os::unix::io::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU64, Ordering, fence};

use crate::error::IpcError;
use crate::time::MonotonicNs;

pub const TRACKING_SHM_MAGIC: [u8; 8] = *b"PICOTRK2";
pub const TRACKING_SHM_ABI_VERSION: u32 = 4;
pub const HAND_JOINT_COUNT: usize = 26;
pub const FACIAL_EXPRESSION_COUNT: usize = 52;

pub const OPTICAL_FLAG_FOV_VALID: u32 = 1 << 0;
pub const OPTICAL_FLAG_IPD_VALID: u32 = 1 << 1;
pub const OPTICAL_FLAG_VIEW_LOCATIONS_VALID: u32 = 1 << 2;
pub const OPTICAL_FLAG_FLOOR_HEIGHT_VALID: u32 = 1 << 3;
const REQUIRED_SHM_SEALS: libc::c_int =
    libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_FUTURE_WRITE;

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
    fn encode_words(&self) -> [u64; OPTICAL_CONFIG_WORDS] {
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

    fn from_words(words: &[u64; OPTICAL_CONFIG_WORDS]) -> Self {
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
    fn encode_words(&self) -> [u64; POSE_FRAME_WORDS] {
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

    fn from_words(words: &[u64; POSE_FRAME_WORDS]) -> Self {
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

struct MmapRegion {
    ptr: *mut TrackingShmLayoutV2,
    len: usize,
}

// SAFETY: `TrackingShmLayoutV2` 头部初始化后只读不变，其余可变字段全部为跨线程/跨进程安全的 `Atomic*`。
unsafe impl Send for MmapRegion {}
unsafe impl Sync for MmapRegion {}

impl Drop for MmapRegion {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            // SAFETY: `self.ptr` 由 `mmap` 成功返回且长度为 `self.len`。
            unsafe {
                let _ = libc::munmap(self.ptr.cast::<libc::c_void>(), self.len);
            }
        }
    }
}

/// `PICOTRK2` 共享内存写端（架构约束为后台单写者实例）。
///
/// 高频位姿发布 `publish_pose` 以及会话世代切换/清理（`set_session_gen`、`clear_session`、`clear_session_if_gen`）
/// 由内部轻量 `Mutex<()>` 串行化，保证跨世代切换与断开时位姿槽与计数一致清零、无竞态；
/// 1Hz 链路遥测与电量更新保持纯无锁原子操作，绝不触碰位姿槽或计数。
pub struct TrackingShmWriter {
    memfd: OwnedFd,
    region: MmapRegion,
    pose_write_lock: Mutex<()>,
}

impl TrackingShmWriter {
    pub fn create(name: &str) -> Result<Self, IpcError> {
        let c_name =
            CString::new(name).map_err(|_| IpcError::InvalidShm("memfd name contains NUL"))?;
        // SAFETY: `c_name` 为合法 NUL 结尾名称，申请 `MFD_CLOEXEC | MFD_ALLOW_SEALING`。
        let raw_fd = unsafe {
            libc::memfd_create(c_name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
        };
        if raw_fd < 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }
        // SAFETY: `raw_fd >= 0` 刚由 `memfd_create` 创建。
        let memfd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let len = size_of::<TrackingShmLayoutV2>();
        // SAFETY: 对新建 `memfd` 设置固定结构体长度。
        if unsafe { libc::ftruncate(memfd.as_raw_fd(), len as libc::off_t) } != 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }

        // SAFETY: 映射新建的 `len` 字节 `memfd` 为读写共享页。
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                memfd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }
        let region = MmapRegion {
            ptr: mapped.cast::<TrackingShmLayoutV2>(),
            len,
        };

        // SAFETY: 导出前由当前进程唯一初始化头部，内核已将整页清零。
        unsafe {
            ptr::write(&raw mut (*region.ptr).magic, TRACKING_SHM_MAGIC);
            ptr::write(&raw mut (*region.ptr).abi_version, TRACKING_SHM_ABI_VERSION);
            ptr::write(&raw mut (*region.ptr).struct_size, len as u32);
        }
        fence(Ordering::Release);

        // SAFETY: 写端完成 MAP_SHARED 映射后立即将 memfd inode 权限收紧为 0o400，
        // 阻止对端通过 `/proc/self/fd/<ro_fd>` 以 `O_RDWR`/`O_WRONLY` 重新打开写句柄。
        if unsafe { libc::fchmod(memfd.as_raw_fd(), 0o400) } < 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }

        // SAFETY: 施加尺寸与 `F_SEAL_FUTURE_WRITE` 锁定；写端已建立的 `MAP_SHARED` 映射继续可写，
        // 后续任何新描述符上的 `write()` 与新的 `PROT_WRITE` `MAP_SHARED` 映射均被内核拒绝。
        let seals = REQUIRED_SHM_SEALS | libc::F_SEAL_SEAL;
        if unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }

        Ok(Self {
            memfd,
            region,
            pose_write_lock: Mutex::new(()),
        })
    }

    /// 通过 `/proc/self/fd/{fd}` 以 `O_RDONLY | O_CLOEXEC` 重新打开只读句柄，
    /// 使内核直接拒绝客户端执行 `PROT_WRITE` 共享映射。
    pub fn export_readonly_fd(&self) -> Result<OwnedFd, IpcError> {
        let proc_path = format!("/proc/self/fd/{}", self.memfd.as_raw_fd());
        let c_path = CString::new(proc_path)
            .map_err(|_| IpcError::InvalidShm("invalid /proc/self/fd path"))?;
        // SAFETY: 重新以 `O_RDONLY | O_CLOEXEC` 打开独立的内核 `struct file` 只读描述项。
        let ro_raw = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if ro_raw < 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }
        // SAFETY: `ro_raw >= 0` 刚由 `open` 返回。
        let ro_fd = unsafe { OwnedFd::from_raw_fd(ro_raw) };

        // SAFETY: 校验返回句柄访问模式确为 `O_RDONLY`。
        let flags = unsafe { libc::fcntl(ro_fd.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }
        if (flags & libc::O_ACCMODE) != libc::O_RDONLY {
            return Err(IpcError::InvalidShm(
                "exported shared memory FD is not read-only",
            ));
        }

        Ok(ro_fd)
    }

    /// 切换会话世代：持 `pose_write_lock` 先将 `session_gen` 归零，清空上一轮残留的
    /// `published_pose_count`、`active_pose_slot` 与双槽位姿状态，再写入新的 `session_gen`，
    /// 避免新会话尚未收到新位姿前暴露上一轮旧位姿或累计帧数。
    pub fn set_session_gen(&self, session_gen: u64) {
        let _guard = self
            .pose_write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let layout = self.layout();
        layout.link.session_gen.store(0, Ordering::Release);
        fence(Ordering::AcqRel);
        Self::reset_pose_state_locked(layout);
        layout
            .link
            .session_gen
            .store(session_gen, Ordering::Release);
    }

    /// 1Hz 链路同步更新：只写 `link` 原子区，绝不触碰 `pose_slots`、`sample_time` 或 `published_pose_count`。
    pub fn update_link_telemetry(&self, ntp_offset_ns: i64, rtt_us: u64, display_period_ns: u64) {
        let link = &self.layout().link;
        link.ntp_offset_ns.store(ntp_offset_ns, Ordering::Relaxed);
        link.rtt_us.store(rtt_us, Ordering::Relaxed);
        link.display_period_ns
            .store(display_period_ns, Ordering::Release);
    }

    /// 电量更新：只写 `link` 电量原子字段，绝不触碰 `pose_slots`、`sample_time` 或 `published_pose_count`。
    pub fn update_battery(&self, battery: &BatteryTelemetryUpdate) {
        let link = &self.layout().link;
        link.hmd_battery_percent
            .store(battery.hmd_percent, Ordering::Relaxed);
        link.hmd_charging
            .store(u8::from(battery.hmd_charging), Ordering::Relaxed);
        link.left_controller_battery_percent
            .store(battery.left_controller_percent, Ordering::Relaxed);
        link.left_controller_charging.store(
            u8::from(battery.left_controller_charging),
            Ordering::Relaxed,
        );
        link.right_controller_battery_percent
            .store(battery.right_controller_percent, Ordering::Relaxed);
        link.right_controller_charging.store(
            u8::from(battery.right_controller_charging),
            Ordering::Release,
        );
    }

    /// 发布一帧高频追踪位姿：写非活跃槽、切换 `active_pose_slot`、递增 `published_pose_count`。
    pub fn publish_pose(&self, session_gen: u64, pose: &PoseFrameData) {
        assert!(session_gen != 0, "publish_pose session_gen must not be 0");
        let _guard = self
            .pose_write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let layout = self.layout();
        layout
            .link
            .session_gen
            .store(session_gen, Ordering::Release);

        let cur_active = (layout.active_pose_slot.load(Ordering::Relaxed) & 1) as usize;
        let target_idx = 1 - cur_active;
        let slot = &layout.pose_slots[target_idx];

        let prev_seq = slot.seq.load(Ordering::Relaxed);
        let odd_seq = (prev_seq | 1).wrapping_add(if (prev_seq & 1) == 0 { 0 } else { 2 });
        slot.seq.store(odd_seq, Ordering::Release);
        fence(Ordering::AcqRel);

        let words = pose.encode_words();
        for (dst_word, &val) in slot.words.iter().zip(words.iter()) {
            dst_word.store(val, Ordering::Relaxed);
        }

        slot.seq.store(odd_seq.wrapping_add(1), Ordering::Release);
        layout
            .active_pose_slot
            .store(target_idx as u64, Ordering::Release);
        layout.published_pose_count.fetch_add(1, Ordering::Release);
    }

    /// 更新动态光学与空间参数槽（FOV 弧度、IPD、双目视图偏移与层高），不触碰高频位姿槽或帧计数。
    pub fn update_optical_config(&self, session_gen: u64, optical: &OpticalConfigData) {
        assert!(
            session_gen != 0,
            "update_optical_config session_gen must not be 0"
        );
        let _guard = self
            .pose_write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let layout = self.layout();
        layout
            .link
            .session_gen
            .store(session_gen, Ordering::Release);

        let slot = &layout.optical;
        let prev_seq = slot.seq.load(Ordering::Relaxed);
        let odd_seq = (prev_seq | 1).wrapping_add(if (prev_seq & 1) == 0 { 0 } else { 2 });
        slot.seq.store(odd_seq, Ordering::Release);
        fence(Ordering::AcqRel);

        let words = optical.encode_words();
        for (dst_word, &val) in slot.words.iter().zip(words.iter()) {
            dst_word.store(val, Ordering::Relaxed);
        }

        slot.seq.store(odd_seq.wrapping_add(1), Ordering::Release);
    }

    /// 会话断开无条件清理：持 `pose_write_lock` 将 `session_gen`、累计位姿计数、双槽位姿状态与动态光学槽同步归零，
    /// 使读取端立即停止返回旧位姿/旧光学参数并复位帧计数。
    pub fn clear_session(&self) {
        let _guard = self
            .pose_write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let layout = self.layout();
        layout.link.session_gen.store(0, Ordering::Release);
        fence(Ordering::AcqRel);
        Self::reset_pose_state_locked(layout);
    }

    /// 仅当共享内存当前 `session_gen` 仍等于 `expected_gen` 时才清零 `session_gen` 及位姿槽与计数，
    /// 防止新会话抢占后被旧会话 `Drop` 误清。
    pub fn clear_session_if_gen(&self, expected_gen: u64) -> bool {
        let _guard = self
            .pose_write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let layout = self.layout();
        if layout
            .link
            .session_gen
            .compare_exchange(expected_gen, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            fence(Ordering::AcqRel);
            Self::reset_pose_state_locked(layout);
            true
        } else {
            false
        }
    }

    fn reset_pose_state_locked(layout: &TrackingShmLayoutV2) {
        // 先归零双槽与光学槽 seq 并做全序屏障，确保并发读取端无法观测到半清零槽位。
        for slot in &layout.pose_slots {
            slot.seq.store(0, Ordering::Release);
        }
        layout.optical.seq.store(0, Ordering::Release);
        fence(Ordering::AcqRel);
        for slot in &layout.pose_slots {
            for word in &slot.words {
                word.store(0, Ordering::Relaxed);
            }
        }
        for word in &layout.optical.words {
            word.store(0, Ordering::Relaxed);
        }
        layout.active_pose_slot.store(0, Ordering::Release);
        layout.published_pose_count.store(0, Ordering::Release);
        fence(Ordering::Release);
    }

    fn layout(&self) -> &TrackingShmLayoutV2 {
        // SAFETY: `self.region.ptr` 已初始化固定头部，其余全部为 `Atomic*` 内部可变字段。
        unsafe { &*self.region.ptr }
    }
}

pub struct TrackingShmReader {
    region: MmapRegion,
}

impl TrackingShmReader {
    pub fn from_readonly_fd(fd: BorrowedFd<'_>) -> Result<Self, IpcError> {
        let expected_len = size_of::<TrackingShmLayoutV2>();
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` 为有效借用句柄，`st` 为栈上有效 `stat` 结构。
        if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) } != 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }
        if st.st_size < expected_len as libc::off_t {
            return Err(IpcError::InvalidShm(
                "shared memory file size smaller than TrackingShmLayoutV2",
            ));
        }

        // SAFETY: 校验服务端导出的 memfd 已施加尺寸封存与 `F_SEAL_FUTURE_WRITE`。
        let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
        if seals < 0 {
            return Err(IpcError::InvalidShm(
                "shared memory FD does not support F_GET_SEALS verification",
            ));
        }
        if (seals & REQUIRED_SHM_SEALS) != REQUIRED_SHM_SEALS {
            return Err(IpcError::InvalidShm(
                "shared memory missing F_SEAL_SHRINK / F_SEAL_GROW / F_SEAL_FUTURE_WRITE seals",
            ));
        }

        // SAFETY: 只读映射 `expected_len` 字节。
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                expected_len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }
        let region = MmapRegion {
            ptr: mapped.cast::<TrackingShmLayoutV2>(),
            len: expected_len,
        };

        fence(Ordering::Acquire);
        // SAFETY: 头部在服务端封存导出前已写入且不可变。
        let (magic, abi_version, struct_size) = unsafe {
            (
                ptr::read(&raw const (*region.ptr).magic),
                ptr::read(&raw const (*region.ptr).abi_version),
                ptr::read(&raw const (*region.ptr).struct_size),
            )
        };
        if magic != TRACKING_SHM_MAGIC {
            return Err(IpcError::InvalidShm("shared memory magic is not PICOTRK2"));
        }
        if abi_version != TRACKING_SHM_ABI_VERSION {
            return Err(IpcError::InvalidShm("shared memory ABI version mismatch"));
        }
        if struct_size != expected_len as u32 {
            return Err(IpcError::InvalidShm(
                "shared memory struct_size does not match local layout",
            ));
        }

        Ok(Self { region })
    }

    pub fn read_link_telemetry(&self) -> LinkTelemetrySnapshot {
        let layout = self.layout();
        let link = &layout.link;
        let session_gen = link.session_gen.load(Ordering::Acquire);
        let display_period_ns = link.display_period_ns.load(Ordering::Acquire);
        let ntp_offset_ns = link.ntp_offset_ns.load(Ordering::Relaxed);
        let rtt_us = link.rtt_us.load(Ordering::Relaxed);
        let battery = BatteryTelemetryUpdate {
            hmd_percent: link.hmd_battery_percent.load(Ordering::Relaxed),
            hmd_charging: link.hmd_charging.load(Ordering::Relaxed) != 0,
            left_controller_percent: link.left_controller_battery_percent.load(Ordering::Relaxed),
            left_controller_charging: link.left_controller_charging.load(Ordering::Relaxed) != 0,
            right_controller_percent: link
                .right_controller_battery_percent
                .load(Ordering::Relaxed),
            right_controller_charging: link.right_controller_charging.load(Ordering::Acquire) != 0,
        };
        let published_pose_count = layout.published_pose_count.load(Ordering::Acquire);
        LinkTelemetrySnapshot {
            session_gen,
            ntp_offset_ns,
            rtt_us,
            display_period_ns,
            battery,
            published_pose_count,
        }
    }

    pub fn read_latest_pose(&self) -> Option<PoseFrameData> {
        let layout = self.layout();
        if layout.link.session_gen.load(Ordering::Acquire) == 0 {
            return None;
        }
        if layout.published_pose_count.load(Ordering::Acquire) == 0 {
            return None;
        }

        for _ in 0..32 {
            let gen_before = layout.link.session_gen.load(Ordering::Acquire);
            if gen_before == 0 {
                return None;
            }
            let idx = (layout.active_pose_slot.load(Ordering::Acquire) & 1) as usize;
            let slot = &layout.pose_slots[idx];
            let seq1 = slot.seq.load(Ordering::Acquire);
            if seq1 == 0 || (seq1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }

            let mut words = [0u64; POSE_FRAME_WORDS];
            for (dst, src) in words.iter_mut().zip(slot.words.iter()) {
                *dst = src.load(Ordering::Relaxed);
            }
            fence(Ordering::Acquire);

            let seq2 = slot.seq.load(Ordering::Acquire);
            let gen_after = layout.link.session_gen.load(Ordering::Acquire);
            if gen_after == 0 {
                return None;
            }
            if seq1 == seq2 && gen_before == gen_after {
                return Some(PoseFrameData::from_words(&words));
            }
            std::hint::spin_loop();
        }
        None
    }

    /// 无锁读取当前会话的动态光学参数（FOV 弧度、IPD、双目视图偏移、层高）；未写入或会话无效时立即返回 `None`。
    pub fn read_optical_config(&self) -> Option<OpticalConfigData> {
        let layout = self.layout();
        if layout.link.session_gen.load(Ordering::Acquire) == 0 {
            return None;
        }

        let slot = &layout.optical;
        for _ in 0..32 {
            let gen_before = layout.link.session_gen.load(Ordering::Acquire);
            if gen_before == 0 {
                return None;
            }
            let seq1 = slot.seq.load(Ordering::Acquire);
            if seq1 == 0 {
                return None;
            }
            if (seq1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }

            let mut words = [0u64; OPTICAL_CONFIG_WORDS];
            for (dst, src) in words.iter_mut().zip(slot.words.iter()) {
                *dst = src.load(Ordering::Relaxed);
            }
            fence(Ordering::Acquire);

            let seq2 = slot.seq.load(Ordering::Acquire);
            let gen_after = layout.link.session_gen.load(Ordering::Acquire);
            if gen_after == 0 {
                return None;
            }
            if seq1 == seq2 && gen_before == gen_after {
                return Some(OpticalConfigData::from_words(&words));
            }
            std::hint::spin_loop();
        }
        None
    }

    fn layout(&self) -> &TrackingShmLayoutV2 {
        // SAFETY: 只读映射在 `self` 存活期内有效，可变区域全为 `Atomic*`。
        unsafe { &*self.region.ptr }
    }
}
