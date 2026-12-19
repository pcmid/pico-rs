//! M2-B 阶段 2 无线桌面出画、VR 双目出画、`"PUPB"` UDP 探针、90 Hz 追踪 → `PICOTRK2` →
//! `libopenxr_pico.so` → `pico-gui` 真实 GPU 端到端联合自测。
//!
//! 隔离红线：
//! - 全程使用 `tempfile::tempdir()` 独立运行目录与 `127.0.0.1:0` 临时端口；
//! - 绝不触碰宿主机活进程、`/run/user/1000/pico-rs`、`~/.config` 或宿主机物理显示模式；
//! - 零显卡型号硬编码、零合成器名称硬编码、零明文密钥或真实设备标识。

#[path = "../common/bitstream_verifier.rs"]
pub(crate) mod bitstream_verifier;
#[path = "../common/in_memory_vdisp.rs"]
pub(crate) mod in_memory_vdisp;

mod bitstream_and_openxr_helpers;
mod desktop_and_audio;
mod desktop_multiscreen;
mod desktop_resize_and_fps;
mod dynamic_channels;
mod et_aadt_and_hello_xr;
mod harness;
mod tracking_and_pupb;
mod vr_stereo_and_exit;
