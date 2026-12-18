//! `pico-ipc`（`v2.0`）：跨进程通信、统一强类型时钟域、`PICOTRK2` 共享内存与 Control/Render 协议定义。
//!
//! 在 `default` 与 `render` 特性下严格保持零 `tokio`、零 `pico-protocol` 依赖。

pub mod error;
pub mod i18n;
pub mod runtime_dir;
pub mod scm_rights;
pub mod shm;
pub mod time;
pub mod version;

#[cfg(feature = "render")]
pub mod render;

#[cfg(feature = "control")]
pub mod control;

pub use error::IpcError;
