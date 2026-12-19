mod frame_sync;
mod registry;
mod render_rpc;
mod session_lifecycle;

use std::time::Duration;

const LOG_TARGET: &str = module_path!();

/// OpenXR 客户端连接仍存活时的 `DestroySession (1 -> 0)` 重建宽限期：
/// 覆盖 `xrizer` / Proton OpenVR->OpenXR 桥接层在初始化阶段快速销毁并重建 `XrSession`（实测 35~90 ms），
/// 防止瞬时 `1 -> 0 -> 1` 误触发拆轨 `Transition` 把正在推流的 VR 会话杀回桌面。
const OPENXR_SESSION_RECREATE_GRACE: Duration = Duration::from_millis(800);

pub use self::registry::OpenXrRegistry;
pub(crate) use self::registry::compute_predicted_display_time_ns;

#[cfg(test)]
mod tests {
    use super::compute_predicted_display_time_ns;

    #[test]
    fn wait_frame_returns_current_monotonic_time_with_strict_1ns_monotonic_guard() {
        let t0: i64 = 50_000_000_000;
        assert_eq!(compute_predicted_display_time_ns(t0, 0), t0);
        // 同一纳秒或时钟回退时仅做 +1ns 严格递增保底，不推前未来整周期
        assert_eq!(compute_predicted_display_time_ns(t0, t0), t0 + 1);
        assert_eq!(compute_predicted_display_time_ns(t0 - 100, t0 + 1), t0 + 2);
        // 正常下一帧直出当前 now_ns
        let t1 = t0 + 11_111_111;
        assert_eq!(compute_predicted_display_time_ns(t1, t0 + 2), t1);
    }
}
