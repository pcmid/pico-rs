//! 全仓唯一系统时钟调用模块。
//!
//! 明确隔离三个时钟域：
//! - [`MonotonicNs`]：`CLOCK_MONOTONIC` 纳秒（与 Linux OpenXR `XrTime` 同源，其微秒换算亦用于 Ch0 `ClockSync` 线缆时间戳 `t1..t4`）；
//! - [`WallUnixUs`]：`CLOCK_REALTIME` 微秒墙钟时间戳；
//! - [`WallUnixMs`]：`CLOCK_REALTIME` 毫秒（专用于日志时间戳与设备最近活跃时间展示）。

use std::mem::{align_of, size_of};

use serde::{Deserialize, Serialize};

#[repr(transparent)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct MonotonicNs(i64);

impl MonotonicNs {
    pub const ZERO: Self = Self(0);

    pub fn now() -> Self {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` 为栈上有效 `timespec` 指针，`CLOCK_MONOTONIC` 在 Linux 内核恒有效。
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) };
        assert_eq!(rc, 0, "clock_gettime(CLOCK_MONOTONIC) failed");
        let ns = i128::from(ts.tv_sec)
            .saturating_mul(1_000_000_000)
            .saturating_add(i128::from(ts.tv_nsec));
        Self(ns.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64)
    }

    pub const fn from_raw_ns(ns: i64) -> Self {
        Self(ns)
    }

    pub const fn as_ns(self) -> i64 {
        self.0
    }

    pub const fn as_us(self) -> i64 {
        self.0 / 1_000
    }

    pub fn now_us() -> i64 {
        Self::now().as_us()
    }

    /// 转换为非负微秒值（用于 Ch0 `ClockSync (cmd=3002)` `u64` 线缆单调时钟字段，负值安全钳制为 `0`）。
    pub const fn as_non_negative_us(self) -> u64 {
        if self.0 <= 0 {
            0
        } else {
            (self.0 / 1_000) as u64
        }
    }

    pub fn now_non_negative_us() -> u64 {
        Self::now().as_non_negative_us()
    }

    pub const fn saturating_sub_ns(self, earlier: Self) -> i64 {
        self.0.saturating_sub(earlier.0)
    }

    pub const fn saturating_add_ns(self, delta_ns: i64) -> Self {
        Self(self.0.saturating_add(delta_ns))
    }

    pub const fn checked_add_ns(self, delta_ns: i64) -> Option<Self> {
        match self.0.checked_add(delta_ns) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    pub fn clamp_min(self, floor: Self) -> Self {
        if self.0 < floor.0 { floor } else { self }
    }
}

#[repr(transparent)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct WallUnixUs(u64);

impl WallUnixUs {
    pub const ZERO: Self = Self(0);

    pub fn now() -> Self {
        let ns = realtime_non_negative_ns();
        Self((ns / 1_000) as u64)
    }

    pub const fn from_raw_us(us: u64) -> Self {
        Self(us)
    }

    pub const fn as_us(self) -> u64 {
        self.0
    }
}

#[repr(transparent)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct WallUnixMs(u64);

impl WallUnixMs {
    pub const ZERO: Self = Self(0);

    pub fn now() -> Self {
        let ns = realtime_non_negative_ns();
        Self((ns / 1_000_000) as u64)
    }

    pub const fn from_raw_ms(ms: u64) -> Self {
        Self(ms)
    }

    pub const fn as_ms(self) -> u64 {
        self.0
    }
}

fn realtime_non_negative_ns() -> u128 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` 为栈上有效 `timespec` 指针，`CLOCK_REALTIME` 在 Linux 内核恒有效。
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &raw mut ts) };
    assert_eq!(rc, 0, "clock_gettime(CLOCK_REALTIME) failed");
    if ts.tv_sec < 0 {
        return 0;
    }
    (ts.tv_sec as u128)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec.max(0) as u128)
}

const _: () = {
    assert!(size_of::<MonotonicNs>() == 8);
    assert!(align_of::<MonotonicNs>() == 8);
    assert!(size_of::<WallUnixUs>() == 8);
    assert!(align_of::<WallUnixUs>() == 8);
    assert!(size_of::<WallUnixMs>() == 8);
    assert!(align_of::<WallUnixMs>() == 8);
};
