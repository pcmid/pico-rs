//! 4K60 流水线并行化、Vulkan Video 低延迟编码、Full Range 色彩还原、
//! 多线程 Tokio 非阻塞回收与帧率/Wi-Fi 遥测专项验证。
//!
//! 隔离红线：
//! - 仅使用 `tempfile::tempdir()` 与 `127.0.0.1:0` 临时端口；
//! - 绝不触碰宿主机活进程、`/run/user/1000/pico-rs`、`~/.config` 或物理显示模式。

#[path = "../common/bitstream_verifier.rs"]
pub(crate) mod bitstream_verifier;
#[path = "../common/in_memory_vdisp.rs"]
pub(crate) mod in_memory_vdisp;

mod benchmark_4k60_hevc;
mod color_and_vr_pipeline;
mod harness;
mod joint_4k60_abr_audio_e2e;
mod telemetry_and_runtime;
