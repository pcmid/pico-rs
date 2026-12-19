//! 双向 PipeWire 音频收发（`Ch 0x03` 固定 `1,920 B` 48kHz 立体声 `s16le`）与
//! 弱网自适应码率（ABR）动态调节单元与端到端集成测试。
//!
//! 隔离红线：
//! - 全程确定性离线可测，零 PipeWire 守护进程依赖，绝不修改宿主机默认声卡/音量/静音状态；
//! - 端到端测试仅使用 `tempfile::tempdir()` 与 `127.0.0.1:0` 临时端口，绝不触碰宿主机进程或 `/run/user/1000/pico-rs`。

#[path = "../common/in_memory_vdisp.rs"]
pub(crate) mod in_memory_vdisp;

mod abr_and_regressions_unit;
mod audio_unit;
mod e2e_bidirectional_audio_abr;
mod e2e_desktop_abr_renegotiation;
mod harness;
