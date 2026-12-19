//! 路线 2 三级自适应桌面采集源 `DesktopCaptureSource` 与无损串流切分辨率管线。
//!
//! 严格遵循动态协议探测与零合成器名称硬编码原则，运行时按三级优先级自动选路：
//! 1. 原生 Wayland `ext-image-copy-capture-v1` + `ext-image-capture-source-v1` + `zwp_linux_dmabuf_v1`
//!    （支持 `paint_cursors`、`CLOCK_MONOTONIC` 时间戳、脏区提取与零拷贝 DMA-BUF 槽位池）；
//! 2. 回退 `zwlr-screencopy-v1`（优先 `linux_dmabuf` 零拷贝，不支持时 `wl_shm` 兜底）；
//! 3. 兜底标准 XDG Desktop Portal `org.freedesktop.portal.ScreenCast`（进程内 `zbus` + 可配置路径
//!    `restore_token` 持久化）+ PipeWire `SPA_DATA_DmaBuf` 零拷贝（不支持时自动回退 `SPA_DATA_MemFd` / `MemPtr`）。
//!
//! 物理屏串流切分辨率红线：全程仅热更新 `FramePreprocessPass` 与 `VideoEncoderBackend` 目标尺寸，
//! 绝对不修改宿主合成器的真实物理显示输出模式。

mod ext_dispatch;
mod ext_loop;
mod ext_session;
mod pipeline;
mod pipewire_backend;
mod pipewire_pod;
mod portal;
mod source;
mod types;
mod wayland_common;
mod wlr_screencopy;

const LOG_TARGET: &str = module_path!();

pub use pipeline::{CapturedDesktopFrameMeta, DesktopStreamError, DesktopStreamPipeline};
pub use pipewire_pod::{
    ParsedPipeWireVideoFormat, PipeWireFormatOffer, build_pipewire_buffers_param_pod,
    build_pipewire_enum_format_pods, build_pipewire_meta_cursor_param_pod,
    parse_pipewire_negotiated_format_pod,
};
pub(crate) use pipewire_pod::{PipeWireCursorVisibilityTracker, PipeWireDmaBufSlotCache};
pub use portal::{
    call_portal_request_with_presubscribe, portal_request_path_for_sender,
    select_portal_cursor_mode,
};
pub use source::{DesktopCaptureSource, probe_wayland_capture_tiers_from_env};
pub use types::{
    CaptureSlotLease, CapturedDesktopFrame, CapturedFrameBacking, DRM_FORMAT_ABGR8888,
    DRM_FORMAT_ABGR2101010, DRM_FORMAT_ARGB8888, DRM_FORMAT_ARGB2101010, DRM_FORMAT_XBGR8888,
    DRM_FORMAT_XBGR2101010, DRM_FORMAT_XRGB8888, DRM_FORMAT_XRGB2101010, DamageRect,
    DesktopCaptureConfig, DesktopCaptureError, DesktopCaptureTier, RestoreTokenStore,
    map_drm_fourcc_to_vk_format,
};

#[cfg(test)]
use std::collections::HashMap;
#[cfg(test)]
use std::io;
#[cfg(test)]
use std::os::fd::{FromRawFd, OwnedFd};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::thread;
#[cfg(test)]
use std::time::{Duration, Instant};

#[cfg(test)]
use ash::vk;
#[cfg(test)]
use pipewire as pw;
#[cfg(test)]
use pipewire::spa::param::video::VideoFormat;
#[cfg(test)]
use wayland_client::{Connection, EventQueue};
#[cfg(test)]
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

#[cfg(test)]
use self::pipewire_pod::{
    decode_pipewire_meta_cursor, is_pipewire_cursor_bitmap_fully_transparent,
};
#[cfg(test)]
use self::portal::open_portal_screencast_session_with_bus_address;
#[cfg(test)]
use self::types::LatestMailbox;
#[cfg(test)]
use self::wayland_common::dispatch_wayland_with_timeout;
#[cfg(test)]
use crate::cursor_style::{
    CursorBitmapSample, CursorObservation, CursorObserver, CursorPixelFormat,
};
#[cfg(test)]
use crate::gpu_vulkan::VulkanGpuContext;

#[cfg(test)]
mod tests;
