use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ash::vk;
use pico_ipc::time::MonotonicNs;

use crate::cursor_style::CursorObserver;
use crate::gpu_vulkan::{ExportedDmaBufImage, GpuVulkanError, ImportedExternalVkImage};

// DRM FourCC 常量（little-endian ASCII 四字符码，符合 Linux UAPI `drm_fourcc.h`）
const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

pub const DRM_FORMAT_XRGB8888: u32 = fourcc(b'X', b'R', b'2', b'4');
pub const DRM_FORMAT_ARGB8888: u32 = fourcc(b'A', b'R', b'2', b'4');
pub const DRM_FORMAT_XBGR8888: u32 = fourcc(b'X', b'B', b'2', b'4');
pub const DRM_FORMAT_ABGR8888: u32 = fourcc(b'A', b'B', b'2', b'4');
pub const DRM_FORMAT_XRGB2101010: u32 = fourcc(b'X', b'R', b'3', b'0');
pub const DRM_FORMAT_ARGB2101010: u32 = fourcc(b'A', b'R', b'3', b'0');
pub const DRM_FORMAT_XBGR2101010: u32 = fourcc(b'X', b'B', b'3', b'0');
pub const DRM_FORMAT_ABGR2101010: u32 = fourcc(b'A', b'B', b'3', b'0');

/// 路线 2 三级自适应桌面采集后端层级。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DesktopCaptureTier {
    /// 第一优先级：原生 Wayland `ext-image-copy-capture-v1` + `zwp_linux_dmabuf_v1`。
    ExtImageCopyCapture,
    /// 第二优先级：原生 Wayland `zwlr-screencopy-v1`（优先 `linux_dmabuf`，回退 `wl_shm`）。
    WlrScreencopy,
    /// 第三优先级：XDG Desktop Portal `org.freedesktop.portal.ScreenCast` + PipeWire `SPA_DATA_DmaBuf` / 内存帧兜底。
    XdgPortalPipeWire,
}

/// 帧脏区矩形（左上角坐标 + 宽高，单位像素）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// 桌面采集配置。
#[derive(Clone, Debug)]
pub struct DesktopCaptureConfig {
    /// 目标物理或虚拟输出连接器名称（如 `"DP-2"` / `"PICODisplay0"` / `"HEADLESS-1"`）；`None` 表示自动选择首个/主输出。
    pub connector_name: Option<String>,
    /// 为 `true` 时，指定 `connector_name` 必须精确匹配到对应 `wl_output`，绝不静默回退到其他屏幕。
    pub strict_connector_match: bool,
    /// 是否将鼠标光标绘制到采集帧中。
    pub paint_cursors: bool,
    /// XDG Desktop Portal `restore_token` 持久化文件路径（必须由调用方显式指定，测试时指向临时隔离目录）。
    pub restore_token_path: Option<PathBuf>,
    /// DMA-BUF 零拷贝循环缓冲槽位数（默认 3 槽，支持采集/最新帧通道/编码三级并行）。
    pub slot_count: usize,
    /// 可选实时光标样式观测回调（由 `ExtImageCopyCaptureBackend` 与 `XdgPortalPipeWireBackend` 推送）。
    pub cursor_observer: Option<CursorObserver>,
}

impl Default for DesktopCaptureConfig {
    fn default() -> Self {
        Self {
            connector_name: None,
            strict_connector_match: false,
            paint_cursors: true,
            restore_token_path: None,
            slot_count: 3,
            cursor_observer: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DesktopCaptureError {
    #[error("Wayland connection or protocol unavailable: {0}")]
    WaylandUnavailable(String),

    #[error("no usable physical display output found: {0}")]
    NoOutput(String),

    #[error("GPU context or DMA-BUF allocation failed: {0}")]
    Gpu(#[from] GpuVulkanError),

    #[error("XDG Desktop Portal ScreenCast failed: {0}")]
    Portal(String),

    #[error("PipeWire video capture failed: {0}")]
    PipeWire(String),

    #[error("desktop capture session stopped")]
    SessionStopped,

    #[error("desktop capture frame failed: {0}")]
    CaptureFailed(String),

    #[error("all desktop capture backends unavailable: {0}")]
    AllTiersUnavailable(String),

    #[error("system I/O error: {0}")]
    Io(#[from] io::Error),
}

/// 可配置路径的 XDG Desktop Portal `restore_token` 持久化存储（绝不硬编码 `~/.config`）。
#[derive(Clone, Debug)]
pub struct RestoreTokenStore {
    path: PathBuf,
}

impl RestoreTokenStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Option<String> {
        let content = fs::read_to_string(&self.path).ok()?;
        let trimmed = content.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    pub fn save(&self, token: &str) -> io::Result<()> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("tmp");
        fs::write(&tmp, format!("{trimmed}\n"))?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn clear(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// 轻量 `eventfd` 唤醒原语，用于跨线程即时唤醒正在 `poll` Wayland 连接的独立采集线程。
#[derive(Debug)]
pub(super) struct WakeEventFd {
    fd: OwnedFd,
}

impl WakeEventFd {
    pub(super) fn new() -> io::Result<Self> {
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    pub(super) fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub(super) fn signal(&self) {
        let val: u64 = 1;
        let _ = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                (&raw const val).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            )
        };
    }

    pub(super) fn drain(&self) {
        let mut buf: u64 = 0;
        let _ = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                (&raw mut buf).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            )
        };
    }
}

/// 容量为 1 的最新帧通道：放入新帧时若已有未被下游取走的旧帧，先弹出旧帧并在锁外立即释放
/// （触发其 `CaptureSlotLease` 归还），确保采集线程不阻塞且缓冲槽零泄漏。
pub(super) struct LatestMailbox<T> {
    state: Mutex<LatestMailboxState<T>>,
    condvar: Condvar,
}

struct LatestMailboxState<T> {
    latest: Option<T>,
    error: Option<DesktopCaptureError>,
    closed: bool,
}

impl<T> LatestMailbox<T> {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(LatestMailboxState {
                latest: None,
                error: None,
                closed: false,
            }),
            condvar: Condvar::new(),
        }
    }

    pub(super) fn push_latest(&self, item: T) {
        let evicted = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                Some(item)
            } else {
                let old = guard.latest.replace(item);
                self.condvar.notify_one();
                old
            }
        };
        // 锁外立即释放被顶替的旧帧，确保其 DMA-BUF 槽位租约立刻归还。
        drop(evicted);
    }

    pub(super) fn push_error(&self, err: DesktopCaptureError) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.error.is_none() {
            guard.error = Some(err);
        }
        guard.closed = true;
        self.condvar.notify_all();
    }

    pub(super) fn close(&self) {
        let evicted = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            let old = guard.latest.take();
            self.condvar.notify_all();
            old
        };
        drop(evicted);
    }

    pub(super) fn recv_timeout(&self, timeout: Duration) -> Result<Option<T>, DesktopCaptureError> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = guard.latest.take() {
                return Ok(Some(item));
            }
            if let Some(err) = guard.error.take() {
                return Err(err);
            }
            if guard.closed {
                return Err(DesktopCaptureError::SessionStopped);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let wait_dur = deadline.saturating_duration_since(now);
            let (next_guard, wait_res) = self
                .condvar
                .wait_timeout(guard, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if wait_res.timed_out()
                && guard.latest.is_none()
                && guard.error.is_none()
                && !guard.closed
            {
                return Ok(None);
            }
        }
    }
}

/// 缓冲槽位归还句柄（`Drop` 或显式 `release()` 时将抓屏缓冲槽位归还为 `Free`，并唤醒等待空闲槽的采集线程）。
#[derive(Debug)]
pub struct CaptureSlotLease {
    slot_index: usize,
    in_use: Arc<AtomicBool>,
    wake_fd: Option<Arc<WakeEventFd>>,
}

impl CaptureSlotLease {
    pub(super) fn new(
        slot_index: usize,
        in_use: Arc<AtomicBool>,
        wake_fd: Option<Arc<WakeEventFd>>,
    ) -> Self {
        Self {
            slot_index,
            in_use,
            wake_fd,
        }
    }

    pub const fn slot_index(&self) -> usize {
        self.slot_index
    }

    pub fn release(self) {
        drop(self);
    }
}

impl Drop for CaptureSlotLease {
    fn drop(&mut self) {
        self.in_use.store(false, Ordering::Release);
        if let Some(wake) = &self.wake_fd {
            wake.signal();
        }
    }
}

/// 单帧桌面采集像素载体（零拷贝 GPU 图像或 CPU 内存回退帧）。
pub enum CapturedFrameBacking {
    /// 零拷贝 DMA-BUF `VkImage`（由 `ext-image-copy-capture-v1` / `zwlr-screencopy-v1` 槽位池持有）。
    PooledDmaBuf {
        image: vk::Image,
        image_view: Option<vk::ImageView>,
        vk_format: vk::Format,
        swap_rb: bool,
        flip_y: bool,
        lease: Option<CaptureSlotLease>,
        /// 保活对应的 `ExportedDmaBufImage`，避免重建缓冲池时提前销毁仍在 GPU 编码中的图像与视图。
        _keepalive: Option<Arc<ExportedDmaBufImage>>,
    },
    /// 零拷贝外部导入 DMA-BUF `VkImage`（如 PipeWire `SPA_DATA_DmaBuf`，按槽位缓存复用）。
    ImportedDmaBuf {
        imported: Arc<ImportedExternalVkImage>,
        swap_rb: bool,
        flip_y: bool,
    },
    /// CPU 内存像素帧（`wl_shm` 或 PipeWire `SPA_DATA_MemFd` / `SPA_DATA_MemPtr` 兜底）。
    CpuPixels {
        pixels: Vec<u8>,
        stride_bytes: u32,
        vk_format: vk::Format,
        swap_rb: bool,
        flip_y: bool,
    },
}

/// 单帧采集结果（携带精准 `CLOCK_MONOTONIC` 时间戳、脏区与零拷贝/内存载体）。
pub struct CapturedDesktopFrame {
    pub tier: DesktopCaptureTier,
    pub width: u32,
    pub height: u32,
    pub timestamp_ns: MonotonicNs,
    pub damage_rects: Vec<DamageRect>,
    pub backing: CapturedFrameBacking,
}

impl CapturedDesktopFrame {
    pub fn is_zero_copy(&self) -> bool {
        matches!(
            self.backing,
            CapturedFrameBacking::PooledDmaBuf { .. } | CapturedFrameBacking::ImportedDmaBuf { .. }
        )
    }

    /// 显式释放上游抓屏缓冲槽位（通常在 GPU 预处理读取完毕回调中触发）。
    pub fn release_slot(&mut self) {
        if let CapturedFrameBacking::PooledDmaBuf { lease, .. } = &mut self.backing {
            let _ = lease.take();
        }
    }
}

/// 映射 DRM FourCC 到对应的 Vulkan 采样格式与是否需要交换 R/B 通道。
pub fn map_drm_fourcc_to_vk_format(drm_fourcc: u32) -> Option<(vk::Format, bool)> {
    match drm_fourcc {
        // 小端内存序 [B, G, R, X/A] -> Vulkan B8G8R8A8_UNORM 采样直接为 (R, G, B, A)
        DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 => Some((vk::Format::B8G8R8A8_UNORM, false)),
        // 小端内存序 [R, G, B, X/A] -> Vulkan R8G8B8A8_UNORM 采样直接为 (R, G, B, A)
        DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888 => Some((vk::Format::R8G8B8A8_UNORM, false)),
        DRM_FORMAT_XRGB2101010 | DRM_FORMAT_ARGB2101010 => {
            Some((vk::Format::A2R10G10B10_UNORM_PACK32, false))
        }
        DRM_FORMAT_XBGR2101010 | DRM_FORMAT_ABGR2101010 => {
            Some((vk::Format::A2B10G10R10_UNORM_PACK32, false))
        }
        _ => None,
    }
}
