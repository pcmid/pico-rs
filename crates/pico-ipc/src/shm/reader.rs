use std::mem::size_of;
use std::os::unix::io::{AsRawFd, BorrowedFd};
use std::ptr;
use std::sync::atomic::{Ordering, fence};

use crate::error::IpcError;

use super::layout::{
    BatteryTelemetryUpdate, LinkTelemetrySnapshot, OPTICAL_CONFIG_WORDS, OpticalConfigData,
    POSE_FRAME_WORDS, PoseFrameData, TRACKING_SHM_ABI_VERSION, TRACKING_SHM_MAGIC,
    TrackingShmLayoutV2,
};
use super::{MmapRegion, REQUIRED_SHM_SEALS};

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
