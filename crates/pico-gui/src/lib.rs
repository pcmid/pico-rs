//! `pico-gui`：基于 `gpui-kit 1.0.0` 与 `pico-ipc v2.0` 的按需启停桌面控制面板。
//!
//! 严禁直接依赖 `pico-protocol`；全部协议设置校验、数值换算与控制通信统一通过 `pico-ipc` 进行。

pub mod agent_launcher;
pub mod export;
pub mod i18n;
pub mod ipc_client;
pub mod lifecycle;
pub mod prefs;
pub mod state;
pub mod ui;
