//! 独立单测试二进制：四态 Swapchain `Acquire -> Wait -> Release -> EndFrame` 多帧联调、
//! 非法顺序拒绝、服务端真实 `SCM_RIGHTS` FD 导入以及 `/proc/self/fd` 零 FD 泄漏严格断言。
//!
//! 独立成单独测试二进制可避免同进程并行测试线程干扰 `/proc/self/fd` 计数基线。

mod four_state_lifecycle;
mod harness;
mod vulkan_fd_import;
mod vulkan_fd_props_msaa;

#[test]
fn four_state_swapchain_multiframe_invalid_order_and_zero_fd_leak() {
    let baseline_fds = harness::count_open_fds();

    four_state_lifecycle::run_four_state_swapchain_lifecycle();

    // 额外验证真实 Vulkan 外部内存 FD 导入路径（含成功接管关闭与中途失败回滚，均严格零 FD 泄漏）
    vulkan_fd_import::verify_vulkan_fd_import_and_rollback_zero_leak(baseline_fds);
    // 额外验证统一 OPAQUE_FD 导入约束（array_size=2 / sample_count>1 / 拒收意外 drm_format_modifier / 禁调 vkGetMemoryFdPropertiesKHR）
    vulkan_fd_props_msaa::verify_vulkan_fd_properties_array_pitch_and_msaa_constraints(
        baseline_fds,
    );

    assert_eq!(
        harness::count_open_fds(),
        baseline_fds,
        "全链路退出后进程打开 FD 数未回到初始基线，存在 FD 泄漏"
    );
}
