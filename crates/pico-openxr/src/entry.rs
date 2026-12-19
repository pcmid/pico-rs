//! OpenXR 1.x 核心 C ABI 入口：协商分派、Instance、System、Session、Space、Swapchain 与 Frame 循环。
//!
//! 全部 `extern "system"` 函数不带 `#[no_mangle]`，仅通过 `xrGetInstanceProcAddr` 返回函数指针，
//! 且统一使用 `abi::ffi_guard` (`catch_unwind`) 包裹。

mod frame;
mod instance_and_system;
mod proc_addr;
mod session;
mod space;
mod swapchain;

const MAX_COMPOSITION_LAYERS: u32 = 16;

pub(crate) use self::instance_and_system::validate_system_id;
pub(crate) use self::proc_addr::xr_get_instance_proc_addr;
pub(crate) use self::space::resolve_space_in_world;

#[cfg(test)]
use self::frame::advance_frame_wake_deadline;
#[cfg(test)]
use self::swapchain::wait_swapchain_ipc_read_timeout;

#[cfg(test)]
mod tests {
    use super::{advance_frame_wake_deadline, wait_swapchain_ipc_read_timeout};
    use pico_ipc::time::MonotonicNs;
    use std::time::Duration;

    #[test]
    fn advance_frame_wake_deadline_paces_at_exact_display_period_and_reanchors_after_stall() {
        let period: i64 = 11_111_111;
        let t0 = MonotonicNs::from_raw_ns(20_000_000_000);
        let w1 = advance_frame_wake_deadline(None, t0, period);
        assert_eq!(w1.as_ns(), t0.as_ns() + period);

        // 正常节拍：按上一目标时刻 + period 步进，无累加漂移
        let w2 = advance_frame_wake_deadline(
            Some(w1),
            MonotonicNs::from_raw_ns(w1.as_ns() + 80_000),
            period,
        );
        assert_eq!(w2.as_ns(), w1.as_ns() + period);

        // 卡顿超时：候选点已早于 now，重锚定 now + period
        let stalled_now = MonotonicNs::from_raw_ns(w2.as_ns() + period * 2);
        let w3 = advance_frame_wake_deadline(Some(w2), stalled_now, period);
        assert_eq!(w3.as_ns(), stalled_now.as_ns() + period);
    }

    #[test]
    fn wait_swapchain_ipc_read_timeout_preserves_long_finite_and_infinite_waits() {
        assert_eq!(
            wait_swapchain_ipc_read_timeout(i64::MIN),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            wait_swapchain_ipc_read_timeout(-1),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            wait_swapchain_ipc_read_timeout(0),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            wait_swapchain_ipc_read_timeout(1_000_000),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            wait_swapchain_ipc_read_timeout(30_000_000_000),
            Some(Duration::from_secs(35))
        );
        // > 60s 有限超时绝不能被硬截断到 60s，必须始终高于服务端实际等待时长
        assert_eq!(
            wait_swapchain_ipc_read_timeout(90_000_000_000),
            Some(Duration::from_secs(95))
        );
        assert_eq!(
            wait_swapchain_ipc_read_timeout(600_000_000_000),
            Some(Duration::from_secs(605))
        );
        // XR_INFINITE_DURATION (i64::MAX) 不设客户端 SO_RCVTIMEO 截断
        assert_eq!(wait_swapchain_ipc_read_timeout(i64::MAX), None);
    }
}
