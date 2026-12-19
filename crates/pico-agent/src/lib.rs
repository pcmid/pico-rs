//! `pico-agent`：独立常驻后台进程核心模块。
//!
//! 绝不链接 `gpui-kit`；`DaemonCore` 由单个异步任务独占持有且内部零 `Mutex`。

pub mod abr;
pub mod audio;
pub mod capabilities;
pub mod channel_table;
pub mod clipboard;
pub mod connection_slot;
pub mod cursor_style;
pub mod daemon_core;
pub mod desktop_capture;
pub mod desktop_input;
pub mod discovery;
pub mod gpu_vulkan;
pub mod gui_ipc;
pub mod host_input_capture;
pub mod logging;
pub mod media_gate;
pub mod openxr_ipc;
pub mod openxr_runtime;
pub mod preprocess;
pub mod protocol_session;
pub mod runtime;
pub mod tracking_ingest;
pub mod tray;
pub mod udp_probe;
pub mod video_encoder;
pub mod virtual_display;
pub mod wireless_stream;

#[cfg(test)]
extern crate self as pico_agent;

pub fn init_logging() {
    logging::init_logging();
}

#[cfg(test)]
mod tests;
