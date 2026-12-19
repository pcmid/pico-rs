//! M2-A 真实 GPU / OpenXR 零拷贝 `SYNC_FD` / Vulkan Video 硬编 / 原生 Wayland 桌面抓屏端到端验证。
//!
//! 隔离红线：
//! - 所有隔离服务端 Socket、配置与 `restore_token` 存储路径一律指向 `tempfile::tempdir()`；
//! - 绝不触碰宿主机正在运行的 `pico-gui` / `pico-agent`、`/run/user/$UID/pico-rs` 或 `~/.config`；
//! - 仅以只读/客户端方式连接本机 Vulkan 设备与 `$WAYLAND_DISPLAY`，绝不修改宿主真实物理显示模式；
//! - 零显卡型号硬编码、零合成器名称硬编码。

#[path = "../common/bitstream_verifier.rs"]
pub(crate) mod bitstream_verifier;

mod desktop_capture_and_pipewire;
mod gpu_probe_swapchain_encode;
mod harness;
mod openxr_drainer_and_hello_xr;
mod openxr_zero_copy_e2e;
mod portal_presubscribe;
mod vk_upload_rig;
