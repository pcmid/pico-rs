use std::ffi::CString;
use std::mem::size_of;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{Ordering, fence};

use crate::error::IpcError;

use super::layout::{
    BatteryTelemetryUpdate, OpticalConfigData, PoseFrameData, TRACKING_SHM_ABI_VERSION,
    TRACKING_SHM_MAGIC, TrackingShmLayoutV2,
};
use super::{MmapRegion, REQUIRED_SHM_SEALS};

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
