//! `pico-protocol`：纯函数式 PICO Connect 线缆协议编解码与按信任边界拆分的配置/事件值类型。
//!
//! 本 crate 不包含任何可变会话对象、不做任何网络或文件 I/O、不依赖 `tokio` 或 `libc`，
//! 也不调用任何系统时钟接口。

pub mod ch0;
pub mod ch1;
pub mod clipboard;
pub mod config;
pub mod device;
pub mod discovery;
pub mod error;
pub mod frame;
pub mod input;
pub mod media;
pub mod messages;
pub mod tracking;

pub use device::friendly_headset_name;
pub use error::ProtocolError;
