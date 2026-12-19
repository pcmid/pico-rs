//! `PICOTRK2`（`abi_version = 3`）物理分槽追踪与动态光学共享内存。
//!
//! - 1Hz 链路与电量原子区 [`LinkTelemetryAtomics`]、90/120Hz 双缓冲位姿槽 [`PoseShmSlot`] 与
//!   动态光学参数槽 [`OpticalShmSlot`] 物理隔离；
//! - `PoseShmSlot` / `OpticalShmSlot` 均使用逐词 `AtomicU64` SeqLock 存取，杜绝跨进程共享内存非原子引用 UB；
//! - 全部 `#[repr(C)]` 结构通过编译期 `const` 断言确保零隐式对齐填充（zero implicit padding）；
//! - `memfd` 创建后施加尺寸封存（`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`），并通过
//!   `/proc/self/fd/{fd}` 以 `O_RDONLY | O_CLOEXEC` 重新打开只读句柄导出给客户端。

mod layout;
mod reader;
mod writer;

pub use self::layout::{
    BatteryTelemetryUpdate, ControllerInputState, EyeFovRad, EyeGazeState, FACIAL_EXPRESSION_COUNT,
    FacialSimulationState, HAND_JOINT_COUNT, HandJointSample, HandSkeletonState,
    LinkTelemetryAtomics, LinkTelemetrySnapshot, MotionPoseState, OPTICAL_CONFIG_WORDS,
    OPTICAL_FLAG_FLOOR_HEIGHT_VALID, OPTICAL_FLAG_FOV_VALID, OPTICAL_FLAG_IPD_VALID,
    OPTICAL_FLAG_VIEW_LOCATIONS_VALID, OpticalConfigData, OpticalShmSlot, POSE_FRAME_WORDS,
    PoseFrameData, PoseShmSlot, Posef, Quatf, TRACKING_SHM_ABI_VERSION, TRACKING_SHM_MAGIC,
    TrackingShmLayoutV2, Vec2f, Vec3f,
};
pub use self::reader::TrackingShmReader;
pub use self::writer::TrackingShmWriter;

const REQUIRED_SHM_SEALS: libc::c_int =
    libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_FUTURE_WRITE;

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
