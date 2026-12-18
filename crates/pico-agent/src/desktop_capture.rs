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

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ash::vk;
use pico_ipc::time::MonotonicNs;
use pipewire as pw;
use pipewire::spa::buffer::DataType;
use pipewire::spa::param::video::{VideoFormat, VideoInfoRaw};
use pipewire::spa::pod::Pod;
use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::utils::{Direction, Fraction, Rectangle};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1, ext_output_image_capture_source_manager_v1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_cursor_session_v1, ext_image_copy_capture_frame_v1,
    ext_image_copy_capture_manager_v1, ext_image_copy_capture_session_v1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::cursor_style::{
    CursorBitmapSample, CursorObservation, CursorObserver, CursorPixelFormat,
};
use crate::gpu_vulkan::{
    ExportedDmaBufImage, GpuVulkanError, ImportedExternalVkImage, VulkanGpuContext,
};
use crate::preprocess::{
    FramePreprocessPass, PreprocessError, PreprocessInputSource, PreprocessSourceRect,
    PreprocessTextureViewDesc,
};
use crate::video_encoder::{EncodedVideoPacket, VideoEncoderBackend, VideoEncoderError};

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
struct WakeEventFd {
    fd: OwnedFd,
}

impl WakeEventFd {
    fn new() -> io::Result<Self> {
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    fn signal(&self) {
        let val: u64 = 1;
        let _ = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                (&raw const val).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            )
        };
    }

    fn drain(&self) {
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
struct LatestMailbox<T> {
    state: Mutex<LatestMailboxState<T>>,
    condvar: Condvar,
}

struct LatestMailboxState<T> {
    latest: Option<T>,
    error: Option<DesktopCaptureError>,
    closed: bool,
}

impl<T> LatestMailbox<T> {
    fn new() -> Self {
        Self {
            state: Mutex::new(LatestMailboxState {
                latest: None,
                error: None,
                closed: false,
            }),
            condvar: Condvar::new(),
        }
    }

    fn push_latest(&self, item: T) {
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

    fn push_error(&self, err: DesktopCaptureError) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.error.is_none() {
            guard.error = Some(err);
        }
        guard.closed = true;
        self.condvar.notify_all();
    }

    fn close(&self) {
        let evicted = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            let old = guard.latest.take();
            self.condvar.notify_all();
            old
        };
        drop(evicted);
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<Option<T>, DesktopCaptureError> {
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
    fn new(slot_index: usize, in_use: Arc<AtomicBool>, wake_fd: Option<Arc<WakeEventFd>>) -> Self {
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

/// 映射 `wl_shm::Format` 到对应的 Vulkan 格式与是否需要交换 R/B 通道。
fn map_wl_shm_format_to_vk(fmt: wl_shm::Format) -> Option<(vk::Format, bool)> {
    match fmt {
        wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888 => {
            Some((vk::Format::B8G8R8A8_UNORM, false))
        }
        wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 => {
            Some((vk::Format::R8G8B8A8_UNORM, false))
        }
        _ => None,
    }
}

fn combine_wayland_monotonic_ns(tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32) -> MonotonicNs {
    let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
    let total = secs
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::from(tv_nsec));
    if total == 0 {
        MonotonicNs::now()
    } else {
        MonotonicNs::from_raw_ns(total.min(i64::MAX as u64) as i64)
    }
}

fn transform_requires_flip_y(transform: WEnum<wl_output::Transform>) -> bool {
    matches!(transform, WEnum::Value(wl_output::Transform::Flipped180))
}

/// 对 Wayland 连接执行带严格超时的事件分派，首轮 `dispatch_pending` 后立刻复查完成条件，
/// 避免事件已在首轮处理完毕却仍继续阻塞等待/超时。
fn dispatch_wayland_with_timeout<S, F>(
    conn: &Connection,
    queue: &mut EventQueue<S>,
    state: &mut S,
    deadline: Instant,
    is_done: F,
) -> Result<bool, DesktopCaptureError>
where
    F: Fn(&S) -> bool,
{
    dispatch_wayland_with_timeout_and_wake(conn, queue, state, deadline, None, is_done)
}

fn dispatch_wayland_with_timeout_and_wake<S, F>(
    conn: &Connection,
    queue: &mut EventQueue<S>,
    state: &mut S,
    deadline: Instant,
    wake_fd: Option<&WakeEventFd>,
    is_done: F,
) -> Result<bool, DesktopCaptureError>
where
    F: Fn(&S) -> bool,
{
    let _ = queue
        .dispatch_pending(state)
        .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))?;
    if is_done(state) {
        return Ok(true);
    }
    conn.flush()
        .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))?;

    let now = Instant::now();
    if now >= deadline {
        return Ok(false);
    }

    if let Some(guard) = queue.prepare_read() {
        let fd = guard.connection_fd().as_raw_fd();
        let remaining_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(i32::MAX as u128) as i32;
        let mut pfds = [
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd.map_or(-1, WakeEventFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if wake_fd.is_some() { 2 } else { 1 };
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, remaining_ms.max(1)) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(true);
            }
            return Err(DesktopCaptureError::Io(err));
        }
        if rc == 0 {
            return Ok(false);
        }
        if wake_fd.is_some() && (pfds[1].revents & libc::POLLIN) != 0 {
            if let Some(wake) = wake_fd {
                wake.drain();
            }
            if (pfds[0].revents & libc::POLLIN) == 0 {
                drop(guard);
                return Ok(true);
            }
        }
        match guard.read() {
            Ok(_) => {}
            Err(wayland_client::backend::WaylandError::Io(ref err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(true);
            }
            Err(e) => return Err(DesktopCaptureError::WaylandUnavailable(e.to_string())),
        }
        let _ = queue
            .dispatch_pending(state)
            .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))?;
    } else {
        // 队列中已有待分发事件，立即分发并由调用方复查状态。
        let _ = queue
            .dispatch_pending(state)
            .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))?;
    }
    Ok(true)
}

/// 匿名内存文件封装（`wl_shm` 兜底路径使用）。
struct ShmBufferSlot {
    fd: OwnedFd,
    mmap_ptr: *mut u8,
    size: usize,
    width: u32,
    height: u32,
    stride: u32,
    vk_format: vk::Format,
    swap_rb: bool,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
}

// SAFETY: `ShmBufferSlot` 仅由所属采集后端独占访问，Drop 时先销毁 Wayland 对象再 munmap。
unsafe impl Send for ShmBufferSlot {}

impl ShmBufferSlot {
    fn create<S>(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<S>,
        width: u32,
        height: u32,
        stride: u32,
        shm_format: wl_shm::Format,
    ) -> Result<Self, DesktopCaptureError>
    where
        S: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
    {
        let (vk_format, swap_rb) = map_wl_shm_format_to_vk(shm_format).ok_or_else(|| {
            DesktopCaptureError::CaptureFailed(format!("unsupported wl_shm format: {shm_format:?}"))
        })?;
        let size = (stride as usize).saturating_mul(height as usize);
        if size == 0 {
            return Err(DesktopCaptureError::CaptureFailed(
                "wl_shm buffer size is 0".to_owned(),
            ));
        }
        let raw_fd = unsafe { libc::memfd_create(c"pico-wl-shm-cap".as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            return Err(DesktopCaptureError::Io(io::Error::last_os_error()));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) } != 0 {
            return Err(DesktopCaptureError::Io(io::Error::last_os_error()));
        }
        let mmap_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if mmap_ptr == libc::MAP_FAILED {
            return Err(DesktopCaptureError::Io(io::Error::last_os_error()));
        }

        let pool = shm.create_pool(fd.as_fd(), size as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            shm_format,
            qh,
            (),
        );
        Ok(Self {
            fd,
            mmap_ptr: mmap_ptr.cast::<u8>(),
            size,
            width,
            height,
            stride,
            vk_format,
            swap_rb,
            pool,
            buffer,
        })
    }

    fn copy_pixels(&self) -> Vec<u8> {
        let slice = unsafe { std::slice::from_raw_parts(self.mmap_ptr, self.size) };
        slice.to_vec()
    }
}

impl Drop for ShmBufferSlot {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        unsafe {
            libc::munmap(self.mmap_ptr.cast(), self.size);
        }
        let _ = &self.fd;
    }
}

/// DMA-BUF 零拷贝抓屏槽位（同时持有服务端 `Arc<ExportedDmaBufImage>` 与合成器 `wl_buffer`）。
struct DmaBufCaptureSlot {
    exported: Arc<ExportedDmaBufImage>,
    wl_buffer: wl_buffer::WlBuffer,
    swap_rb: bool,
    in_use: Arc<AtomicBool>,
    ever_captured: bool,
}

impl Drop for DmaBufCaptureSlot {
    fn drop(&mut self) {
        self.wl_buffer.destroy();
    }
}

fn create_dmabuf_wl_buffer<S>(
    dmabuf: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    qh: &QueueHandle<S>,
    exported: &ExportedDmaBufImage,
    drm_fourcc: u32,
) -> wl_buffer::WlBuffer
where
    S: Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, ()>
        + Dispatch<wl_buffer::WlBuffer, ()>
        + 'static,
{
    let params = dmabuf.create_params(qh, ());
    let mod_hi = (exported.modifier >> 32) as u32;
    let mod_lo = (exported.modifier & 0xFFFF_FFFF) as u32;
    params.add(
        exported.fd.as_fd(),
        0,
        exported.offset,
        exported.row_pitch,
        mod_hi,
        mod_lo,
    );
    let buf = params.create_immed(
        exported.width as i32,
        exported.height as i32,
        drm_fourcc,
        zwp_linux_buffer_params_v1::Flags::empty(),
        qh,
        (),
    );
    params.destroy();
    buf
}

// =============================================================================
// 第一优先级：原生 Wayland `ext-image-copy-capture-v1` + `zwp_linux_dmabuf_v1`
// =============================================================================

#[derive(Clone, Debug)]
struct WaylandOutputEntry {
    output: wl_output::WlOutput,
    name: Option<String>,
}

#[derive(Default)]
struct ExtConstraints {
    width: u32,
    height: u32,
    dmabuf_formats: Vec<(u32, Vec<u64>)>,
    shm_formats: Vec<wl_shm::Format>,
    done: bool,
    stopped: bool,
    updated_since_alloc: bool,
}

#[derive(Default)]
struct ExtFrameOutcome {
    transform: Option<WEnum<wl_output::Transform>>,
    damage: Vec<DamageRect>,
    presentation_time: Option<MonotonicNs>,
    ready: bool,
    failed: Option<WEnum<ext_image_copy_capture_frame_v1::FailureReason>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtSessionKind {
    MainVideo,
    PointerCursor,
}

fn pick_cursor_shm_format(
    formats: &[wl_shm::Format],
) -> Option<(wl_shm::Format, CursorPixelFormat)> {
    if formats.contains(&wl_shm::Format::Argb8888) {
        return Some((wl_shm::Format::Argb8888, CursorPixelFormat::BgraPremul));
    }
    if formats.contains(&wl_shm::Format::Abgr8888) {
        return Some((wl_shm::Format::Abgr8888, CursorPixelFormat::RgbaPremul));
    }
    if formats.contains(&wl_shm::Format::Xrgb8888) {
        return Some((wl_shm::Format::Xrgb8888, CursorPixelFormat::BgraPremul));
    }
    if formats.contains(&wl_shm::Format::Xbgr8888) {
        return Some((wl_shm::Format::Xbgr8888, CursorPixelFormat::RgbaPremul));
    }
    None
}

struct ExtCaptureState {
    outputs: Vec<WaylandOutputEntry>,
    pointer: Option<wl_pointer::WlPointer>,
    constraints: ExtConstraints,
    frame_outcome: ExtFrameOutcome,
    cursor_constraints: ExtConstraints,
    cursor_frame_outcome: ExtFrameOutcome,
    cursor_entered: bool,
    cursor_leave_pending: bool,
    cursor_pending_hotspot: (i32, i32),
    cursor_active_hotspot: (i32, i32),
    cursor_observer: Option<CursorObserver>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ExtCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, usize> for ExtCaptureState {
    fn event(
        state: &mut Self,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        data: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(entry) = state.outputs.get_mut(*data)
        {
            entry.name = Some(name);
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for ExtCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm::WlShm,
        _event: wl_shm::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for ExtCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm_pool::WlShmPool,
        _event: wl_shm_pool::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for ExtCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for ExtCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        _event: zwp_linux_dmabuf_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, ()> for ExtCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        _event: zwp_linux_buffer_params_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1, ()>
    for ExtCaptureState
{
    fn event(
        _state: &mut Self,
        _proxy: &ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        _event: ext_output_image_capture_source_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_image_capture_source_v1::ExtImageCaptureSourceV1, ()> for ExtCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        _event: ext_image_capture_source_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1, ()>
    for ExtCaptureState
{
    fn event(
        _state: &mut Self,
        _proxy: &ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
        _event: ext_image_copy_capture_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for ExtCaptureState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
            && caps.contains(wl_seat::Capability::Pointer)
            && state.pointer.is_none()
        {
            state.pointer = Some(seat.get_pointer(qh, ()));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for ExtCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_pointer::WlPointer,
        _event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1, ()>
    for ExtCaptureState
{
    fn event(
        state: &mut Self,
        _proxy: &ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_cursor_session_v1::Event;
        match event {
            Event::Enter => {
                state.cursor_entered = true;
                state.cursor_leave_pending = false;
            }
            Event::Leave => {
                state.cursor_entered = false;
                state.cursor_leave_pending = true;
            }
            Event::Position { x, y } => {
                // Zero-copy on pure cursor motion: forward buffer-space hotspot coordinates directly
                // without copying cursor pixels or perturbing cursor style classification.
                if state.constraints.width > 0
                    && state.constraints.height > 0
                    && let Some(observer) = state.cursor_observer.as_ref()
                {
                    observer.notify(CursorObservation::Position {
                        x,
                        y,
                        output_width: state.constraints.width,
                        output_height: state.constraints.height,
                    });
                }
            }
            Event::Hotspot { x, y } => {
                // Per ext-image-copy-capture-v1, hotspot applies on the next cursor frame ready.
                state.cursor_pending_hotspot = (x, y);
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1, ExtSessionKind>
    for ExtCaptureState
{
    fn event(
        state: &mut Self,
        _proxy: &ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        kind: &ExtSessionKind,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        let constraints = match kind {
            ExtSessionKind::MainVideo => &mut state.constraints,
            ExtSessionKind::PointerCursor => &mut state.cursor_constraints,
        };
        match event {
            Event::BufferSize { width, height } => {
                if constraints.done {
                    constraints.dmabuf_formats.clear();
                    constraints.shm_formats.clear();
                    constraints.done = false;
                }
                constraints.width = width;
                constraints.height = height;
            }
            Event::DmabufFormat { format, modifiers } => {
                let mut mods = Vec::with_capacity(modifiers.len() / 8);
                for &chunk in modifiers.as_chunks::<8>().0 {
                    mods.push(u64::from_ne_bytes(chunk));
                }
                constraints.dmabuf_formats.push((format, mods));
            }
            Event::ShmFormat {
                format: WEnum::Value(fmt),
            } => {
                constraints.shm_formats.push(fmt);
            }
            Event::Done => {
                constraints.done = true;
                constraints.updated_since_alloc = true;
            }
            Event::Stopped => {
                constraints.stopped = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1, ExtSessionKind>
    for ExtCaptureState
{
    fn event(
        state: &mut Self,
        _proxy: &ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        kind: &ExtSessionKind,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        let outcome = match kind {
            ExtSessionKind::MainVideo => &mut state.frame_outcome,
            ExtSessionKind::PointerCursor => &mut state.cursor_frame_outcome,
        };
        match event {
            Event::Transform { transform } => {
                outcome.transform = Some(transform);
            }
            Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                if width > 0 && height > 0 {
                    outcome.damage.push(DamageRect {
                        x,
                        y,
                        width: width as u32,
                        height: height as u32,
                    });
                }
            }
            Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                outcome.presentation_time =
                    Some(combine_wayland_monotonic_ns(tv_sec_hi, tv_sec_lo, tv_nsec));
            }
            Event::Ready => {
                outcome.ready = true;
            }
            Event::Failed { reason } => {
                outcome.failed = Some(reason);
            }
            _ => {}
        }
    }
}

enum ExtBufferPool {
    DmaBuf {
        slots: Vec<DmaBufCaptureSlot>,
        next_slot: usize,
    },
    Shm {
        slot: ShmBufferSlot,
    },
}

struct ExtWaylandSession {
    ctx: Arc<VulkanGpuContext>,
    conn: Connection,
    queue: EventQueue<ExtCaptureState>,
    state: ExtCaptureState,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    source_mgr: ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    capture_mgr: ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
    source: ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    session: ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
    paint_cursors: bool,
    slot_count: usize,
    pool: Option<ExtBufferPool>,
    active_frame: Option<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1>,
    active_slot_index: Option<usize>,
    cursor_observer: Option<CursorObserver>,
    cursor_session:
        Option<ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1>,
    cursor_capture_session: Option<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1>,
    cursor_shm: Option<(ShmBufferSlot, CursorPixelFormat)>,
    cursor_frame: Option<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1>,
    wake_fd: Arc<WakeEventFd>,
}

impl ExtWaylandSession {
    fn open_with_connection(
        conn: Connection,
        ctx: Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
        wake_fd: Arc<WakeEventFd>,
    ) -> Result<Self, DesktopCaptureError> {
        let (globals, mut queue) = registry_queue_init::<ExtCaptureState>(&conn)
            .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))?;
        let qh = queue.handle();

        let source_mgr = globals
            .bind::<ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1, _, _>(&qh, 1..=1, ())
            .map_err(|e| {
                DesktopCaptureError::WaylandUnavailable(format!(
                    "missing ext_output_image_capture_source_manager_v1: {e}"
                ))
            })?;
        let capture_mgr = globals
            .bind::<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1, _, _>(
                &qh,
                1..=1,
                (),
            )
            .map_err(|e| {
                DesktopCaptureError::WaylandUnavailable(format!(
                    "missing ext_image_copy_capture_manager_v1: {e}"
                ))
            })?;
        let dmabuf = globals
            .bind::<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, _, _>(&qh, 2..=6, ())
            .ok();
        let shm = globals.bind::<wl_shm::WlShm, _, _>(&qh, 1..=2, ()).ok();
        let seat = if config.cursor_observer.is_some() {
            globals.bind::<wl_seat::WlSeat, _, _>(&qh, 1..=5, ()).ok()
        } else {
            None
        };

        let mut outputs = Vec::new();
        globals.contents().with_list(|list| {
            for global in list {
                if global.interface == "wl_output" {
                    let idx = outputs.len();
                    let ver = global.version.min(4);
                    let output = globals.registry().bind::<wl_output::WlOutput, _, _>(
                        global.name,
                        ver,
                        &qh,
                        idx,
                    );
                    outputs.push(WaylandOutputEntry { output, name: None });
                }
            }
        });
        if outputs.is_empty() {
            return Err(DesktopCaptureError::NoOutput(
                "Wayland compositor advertised no wl_output".to_owned(),
            ));
        }

        let mut state = ExtCaptureState {
            outputs,
            pointer: None,
            constraints: ExtConstraints::default(),
            frame_outcome: ExtFrameOutcome::default(),
            cursor_constraints: ExtConstraints::default(),
            cursor_frame_outcome: ExtFrameOutcome::default(),
            cursor_entered: false,
            cursor_leave_pending: false,
            cursor_pending_hotspot: (0, 0),
            cursor_active_hotspot: (0, 0),
            cursor_observer: config.cursor_observer.clone(),
        };
        queue
            .roundtrip(&mut state)
            .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))?;

        let selected_output = if let Some(target_name) = config.connector_name.as_deref() {
            let matched = state
                .outputs
                .iter()
                .find(|o| o.name.as_deref() == Some(target_name))
                .map(|o| o.output.clone());
            if config.strict_connector_match {
                matched.ok_or_else(|| {
                    DesktopCaptureError::NoOutput(format!(
                        "target Wayland output '{target_name}' not found"
                    ))
                })?
            } else {
                matched
                    .or_else(|| state.outputs.first().map(|o| o.output.clone()))
                    .ok_or_else(|| {
                        DesktopCaptureError::NoOutput("no bindable wl_output found".to_owned())
                    })?
            }
        } else {
            state
                .outputs
                .first()
                .map(|o| o.output.clone())
                .ok_or_else(|| {
                    DesktopCaptureError::NoOutput("no bindable wl_output found".to_owned())
                })?
        };

        let source = source_mgr.create_source(&selected_output, &qh, ());
        let opts = if config.paint_cursors {
            ext_image_copy_capture_manager_v1::Options::PaintCursors
        } else {
            ext_image_copy_capture_manager_v1::Options::empty()
        };
        let session = capture_mgr.create_session(&source, opts, &qh, ExtSessionKind::MainVideo);

        let (cursor_session, cursor_capture_session) = if config.cursor_observer.is_some()
            && let Some(pointer) = state.pointer.as_ref()
        {
            let cs = capture_mgr.create_pointer_cursor_session(&source, pointer, &qh, ());
            let cap = cs.get_capture_session(&qh, ExtSessionKind::PointerCursor);
            (Some(cs), Some(cap))
        } else {
            (None, None)
        };

        let deadline = Instant::now() + Duration::from_secs(2);
        while !state.constraints.done && !state.constraints.stopped {
            if !dispatch_wayland_with_timeout(&conn, &mut queue, &mut state, deadline, |s| {
                s.constraints.done || s.constraints.stopped
            })? {
                break;
            }
        }
        if state.constraints.stopped {
            return Err(DesktopCaptureError::SessionStopped);
        }
        if !state.constraints.done || state.constraints.width == 0 || state.constraints.height == 0
        {
            return Err(DesktopCaptureError::CaptureFailed(
                "no ext-image-copy-capture-v1 buffer constraints received".to_owned(),
            ));
        }

        let mut backend = Self {
            ctx,
            conn,
            queue,
            state,
            dmabuf,
            shm,
            seat,
            source_mgr,
            capture_mgr,
            source,
            session,
            paint_cursors: config.paint_cursors,
            slot_count: config.slot_count.clamp(1, 6),
            pool: None,
            active_frame: None,
            active_slot_index: None,
            cursor_observer: config.cursor_observer.clone(),
            cursor_session,
            cursor_capture_session,
            cursor_shm: None,
            cursor_frame: None,
            wake_fd,
        };
        backend.rebuild_buffer_pool()?;
        Ok(backend)
    }

    fn rebuild_buffer_pool(&mut self) -> Result<(), DesktopCaptureError> {
        let w = self.state.constraints.width;
        let h = self.state.constraints.height;
        if w == 0 || h == 0 {
            return Err(DesktopCaptureError::CaptureFailed(
                "invalid capture constraint dimensions 0x0".to_owned(),
            ));
        }

        // 先释放旧池（下游在途帧各自通过 Arc<ExportedDmaBufImage> 保活，无 UAF 风险）
        self.pool = None;
        let qh = self.queue.handle();

        // 优先零拷贝 DMA-BUF 槽位池（默认 3 槽）
        if let Some(dmabuf) = self.dmabuf.as_ref()
            && self.ctx.supports_dma_buf_modifier()
        {
            for (fourcc_code, modifiers) in &self.state.constraints.dmabuf_formats {
                let Some((vk_fmt, swap_rb)) = map_drm_fourcc_to_vk_format(*fourcc_code) else {
                    continue;
                };
                const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
                let explicit_mods: Vec<u64> = modifiers
                    .iter()
                    .copied()
                    .filter(|&m| m != DRM_FORMAT_MOD_INVALID)
                    .collect();
                let mut slots = Vec::with_capacity(self.slot_count);
                let mut ok = true;
                for _ in 0..self.slot_count {
                    match self
                        .ctx
                        .allocate_exportable_dmabuf_image(w, h, vk_fmt, &explicit_mods)
                    {
                        Ok(exported) => {
                            let exported = Arc::new(exported);
                            let wl_buffer =
                                create_dmabuf_wl_buffer(dmabuf, &qh, &exported, *fourcc_code);
                            slots.push(DmaBufCaptureSlot {
                                exported,
                                wl_buffer,
                                swap_rb,
                                in_use: Arc::new(AtomicBool::new(false)),
                                ever_captured: false,
                            });
                        }
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && !slots.is_empty() {
                    self.state.constraints.updated_since_alloc = false;
                    self.pool = Some(ExtBufferPool::DmaBuf {
                        slots,
                        next_slot: 0,
                    });
                    return Ok(());
                }
            }
        }

        // 兜底 wl_shm
        if let Some(shm) = self.shm.as_ref() {
            for &shm_fmt in &self.state.constraints.shm_formats {
                if map_wl_shm_format_to_vk(shm_fmt).is_none() {
                    continue;
                }
                if let Ok(slot) = ShmBufferSlot::create(shm, &qh, w, h, w * 4, shm_fmt) {
                    self.state.constraints.updated_since_alloc = false;
                    self.pool = Some(ExtBufferPool::Shm { slot });
                    return Ok(());
                }
            }
        }

        Err(DesktopCaptureError::CaptureFailed(
            "failed to allocate DMA-BUF or wl_shm capture buffer under compositor constraints"
                .to_owned(),
        ))
    }

    fn try_issue_next_capture(&mut self) -> Result<bool, DesktopCaptureError> {
        if self.active_frame.is_some() {
            return Ok(true);
        }
        let w = self.state.constraints.width as i32;
        let h = self.state.constraints.height as i32;
        let qh = self.queue.handle();
        self.state.frame_outcome = ExtFrameOutcome::default();

        let (wl_buf, slot_idx) = match self.pool.as_mut().expect("pool initialized") {
            ExtBufferPool::DmaBuf { slots, next_slot } => {
                let count = slots.len();
                let mut picked = None;
                for offset in 0..count {
                    let idx = (*next_slot + offset) % count;
                    if !slots[idx].in_use.load(Ordering::Acquire) {
                        picked = Some(idx);
                        *next_slot = (idx + 1) % count;
                        break;
                    }
                }
                let Some(idx) = picked else {
                    return Ok(false);
                };
                slots[idx].in_use.store(true, Ordering::Release);
                (slots[idx].wl_buffer.clone(), idx)
            }
            ExtBufferPool::Shm { slot } => (slot.buffer.clone(), 0),
        };

        let frame = self.session.create_frame(&qh, ExtSessionKind::MainVideo);
        frame.attach_buffer(&wl_buf);
        frame.damage_buffer(0, 0, w, h);
        frame.capture();
        self.active_frame = Some(frame);
        self.active_slot_index = Some(slot_idx);
        self.conn
            .flush()
            .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))?;
        Ok(true)
    }

    fn step_cursor_capture(&mut self) {
        let Some(observer) = self.cursor_observer.clone() else {
            return;
        };

        if self.state.cursor_leave_pending {
            self.state.cursor_leave_pending = false;
            observer.notify(CursorObservation::Hidden);
        }

        if self.state.cursor_constraints.stopped {
            if let Some(frame) = self.cursor_frame.take() {
                frame.destroy();
            }
            self.cursor_shm = None;
            return;
        }

        // Complete pending cursor frame if ready or failed.
        if self.state.cursor_frame_outcome.ready || self.state.cursor_frame_outcome.failed.is_some()
        {
            if let Some(frame) = self.cursor_frame.take() {
                frame.destroy();
            }
            if let Some(reason) = self.state.cursor_frame_outcome.failed.take() {
                self.state.cursor_frame_outcome.ready = false;
                match reason {
                    WEnum::Value(
                        ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints,
                    ) => {
                        self.state.cursor_constraints.updated_since_alloc = true;
                    }
                    WEnum::Value(ext_image_copy_capture_frame_v1::FailureReason::Stopped) => {
                        self.state.cursor_constraints.stopped = true;
                        return;
                    }
                    _ => {}
                }
            } else if self.state.cursor_frame_outcome.ready {
                self.state.cursor_frame_outcome.ready = false;
                self.state.cursor_active_hotspot = self.state.cursor_pending_hotspot;
                if let Some((slot, pixel_fmt)) = self.cursor_shm.as_ref() {
                    let sample = CursorBitmapSample {
                        width: slot.width,
                        height: slot.height,
                        stride: slot.stride,
                        hotspot_x: self.state.cursor_active_hotspot.0,
                        hotspot_y: self.state.cursor_active_hotspot.1,
                        format: *pixel_fmt,
                        pixels: slot.copy_pixels(),
                    };
                    observer.notify(CursorObservation::Bitmap(sample));
                }
            }
        }

        // Rebuild tiny wl_shm buffer when cursor constraints change.
        if self.state.cursor_constraints.done
            && (self.state.cursor_constraints.updated_since_alloc || self.cursor_shm.is_none())
            && self.state.cursor_constraints.width > 0
            && self.state.cursor_constraints.height > 0
        {
            if let Some(frame) = self.cursor_frame.take() {
                frame.destroy();
            }
            self.cursor_shm = None;
            let w = self.state.cursor_constraints.width;
            let h = self.state.cursor_constraints.height;
            if let Some(shm) = self.shm.as_ref()
                && let Some((shm_fmt, pixel_fmt)) =
                    pick_cursor_shm_format(&self.state.cursor_constraints.shm_formats)
            {
                let qh = self.queue.handle();
                if let Ok(slot) = ShmBufferSlot::create(shm, &qh, w, h, w * 4, shm_fmt) {
                    self.cursor_shm = Some((slot, pixel_fmt));
                    self.state.cursor_constraints.updated_since_alloc = false;
                }
            }
        }

        // Arm the next cursor capture frame (compositor only completes it when the cursor image changes).
        if self.cursor_frame.is_none()
            && let (Some(cap_session), Some((slot, _))) = (
                self.cursor_capture_session.as_ref(),
                self.cursor_shm.as_ref(),
            )
        {
            let qh = self.queue.handle();
            self.state.cursor_frame_outcome = ExtFrameOutcome::default();
            let frame = cap_session.create_frame(&qh, ExtSessionKind::PointerCursor);
            frame.attach_buffer(&slot.buffer);
            frame.damage_buffer(0, 0, slot.width as i32, slot.height as i32);
            frame.capture();
            self.cursor_frame = Some(frame);
            let _ = self.conn.flush();
        }
    }

    /// Dynamically recreate ONLY the `MainVideo` capture session on the existing `source` to
    /// toggle `Options::PaintCursors` (off in PCH unified 3D cursor mode, on in local desktop mode)
    /// while leaving the separate `PointerCursor` session untouched.
    fn reconfigure_paint_cursors(
        &mut self,
        paint_cursors: bool,
    ) -> Result<(), DesktopCaptureError> {
        if self.paint_cursors == paint_cursors {
            return Ok(());
        }
        if let Some(frame) = self.active_frame.take() {
            frame.destroy();
        }
        if let Some(idx) = self.active_slot_index.take()
            && let Some(ExtBufferPool::DmaBuf { slots, .. }) = self.pool.as_mut()
            && let Some(s) = slots.get(idx)
        {
            s.in_use.store(false, Ordering::Release);
        }
        self.session.destroy();
        self.state.constraints = ExtConstraints::default();
        self.state.frame_outcome = ExtFrameOutcome::default();

        let qh = self.queue.handle();
        let opts = if paint_cursors {
            ext_image_copy_capture_manager_v1::Options::PaintCursors
        } else {
            ext_image_copy_capture_manager_v1::Options::empty()
        };
        self.session =
            self.capture_mgr
                .create_session(&self.source, opts, &qh, ExtSessionKind::MainVideo);
        self.paint_cursors = paint_cursors;
        let _ = self.conn.flush();

        let deadline = Instant::now() + Duration::from_secs(2);
        while !self.state.constraints.done && !self.state.constraints.stopped {
            if !dispatch_wayland_with_timeout(
                &self.conn,
                &mut self.queue,
                &mut self.state,
                deadline,
                |s| s.constraints.done || s.constraints.stopped,
            )? {
                break;
            }
        }
        if self.state.constraints.stopped {
            return Err(DesktopCaptureError::SessionStopped);
        }
        if !self.state.constraints.done
            || self.state.constraints.width == 0
            || self.state.constraints.height == 0
        {
            return Err(DesktopCaptureError::CaptureFailed(
                "no ext-image-copy-capture-v1 constraints after paint_cursors toggle".to_owned(),
            ));
        }
        tracing::info!(
            paint_cursors,
            "reconfigured ext-image-copy-capture-v1 MainVideo paint_cursors without resetting stream"
        );
        self.rebuild_buffer_pool()
    }

    fn run_capture_loop(
        &mut self,
        stop_flag: &AtomicBool,
        desired_paint_cursors: &AtomicBool,
        mailbox: &LatestMailbox<CapturedDesktopFrame>,
    ) {
        let mut constraint_retries = 0u32;
        while !stop_flag.load(Ordering::Acquire) {
            let want_paint = desired_paint_cursors.load(Ordering::Acquire);
            if want_paint != self.paint_cursors
                && let Err(err) = self.reconfigure_paint_cursors(want_paint)
            {
                mailbox.push_error(err);
                break;
            }
            if self.state.constraints.stopped {
                mailbox.push_error(DesktopCaptureError::SessionStopped);
                break;
            }
            self.step_cursor_capture();
            if self.state.constraints.updated_since_alloc || self.pool.is_none() {
                if let Some(frame) = self.active_frame.take() {
                    frame.destroy();
                }
                if let Some(idx) = self.active_slot_index.take()
                    && let Some(ExtBufferPool::DmaBuf { slots, .. }) = self.pool.as_mut()
                    && let Some(s) = slots.get(idx)
                {
                    s.in_use.store(false, Ordering::Release);
                }
                if let Err(err) = self.rebuild_buffer_pool() {
                    mailbox.push_error(err);
                    break;
                }
            }

            // 只要存在空闲槽位，立刻向合成器提交下一帧采集请求，不等待下游编码结束
            match self.try_issue_next_capture() {
                Ok(true) => {}
                Ok(false) => {
                    // 全部槽位暂时均被下游持有：在 Wayland FD + wake_fd 上短等，租约一归还立即唤醒
                    let deadline = Instant::now() + Duration::from_millis(25);
                    if let Err(err) = dispatch_wayland_with_timeout_and_wake(
                        &self.conn,
                        &mut self.queue,
                        &mut self.state,
                        deadline,
                        Some(&self.wake_fd),
                        |s| s.constraints.stopped || s.constraints.updated_since_alloc,
                    ) {
                        mailbox.push_error(err);
                        break;
                    }
                    continue;
                }
                Err(err) => {
                    mailbox.push_error(err);
                    break;
                }
            }

            let deadline = Instant::now() + Duration::from_millis(50);
            match dispatch_wayland_with_timeout_and_wake(
                &self.conn,
                &mut self.queue,
                &mut self.state,
                deadline,
                Some(&self.wake_fd),
                |s| {
                    s.frame_outcome.ready
                        || s.frame_outcome.failed.is_some()
                        || s.constraints.stopped
                        || s.cursor_frame_outcome.ready
                        || s.cursor_frame_outcome.failed.is_some()
                        || s.cursor_leave_pending
                        || s.cursor_constraints.updated_since_alloc
                },
            ) {
                Ok(_) => {}
                Err(err) => {
                    mailbox.push_error(err);
                    break;
                }
            }

            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            self.step_cursor_capture();
            if self.state.constraints.stopped {
                mailbox.push_error(DesktopCaptureError::SessionStopped);
                break;
            }
            if !self.state.frame_outcome.ready && self.state.frame_outcome.failed.is_none() {
                // 画面无变化超时：保留在途 active_frame 继续等待
                continue;
            }

            if let Some(frame) = self.active_frame.take() {
                frame.destroy();
            }
            let slot_idx = self.active_slot_index.take().unwrap_or(0);

            if let Some(reason) = self.state.frame_outcome.failed.take() {
                if let Some(ExtBufferPool::DmaBuf { slots, .. }) = self.pool.as_mut()
                    && let Some(s) = slots.get(slot_idx)
                {
                    s.in_use.store(false, Ordering::Release);
                }
                match reason {
                    WEnum::Value(
                        ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints,
                    ) => {
                        constraint_retries += 1;
                        if constraint_retries > 5 {
                            mailbox.push_error(DesktopCaptureError::CaptureFailed(
                                "ext-image-copy-capture-v1 buffer constraint retries exhausted"
                                    .to_owned(),
                            ));
                            break;
                        }
                        let _ = self.queue.roundtrip(&mut self.state);
                        if let Err(err) = self.rebuild_buffer_pool() {
                            mailbox.push_error(err);
                            break;
                        }
                        continue;
                    }
                    WEnum::Value(ext_image_copy_capture_frame_v1::FailureReason::Stopped) => {
                        self.state.constraints.stopped = true;
                        mailbox.push_error(DesktopCaptureError::SessionStopped);
                        break;
                    }
                    other => {
                        mailbox.push_error(DesktopCaptureError::CaptureFailed(format!(
                            "ext-image-copy-capture-v1 frame capture failed: {other:?}"
                        )));
                        break;
                    }
                }
            }

            constraint_retries = 0;

            let flip_y = self
                .state
                .frame_outcome
                .transform
                .is_some_and(transform_requires_flip_y);
            let timestamp_ns = self
                .state
                .frame_outcome
                .presentation_time
                .unwrap_or_else(MonotonicNs::now);
            let damage_rects = std::mem::take(&mut self.state.frame_outcome.damage);
            let width = self.state.constraints.width;
            let height = self.state.constraints.height;

            let backing = match self.pool.as_mut().expect("pool initialized") {
                ExtBufferPool::DmaBuf { slots, .. } => {
                    let slot = &mut slots[slot_idx];
                    slot.ever_captured = true;
                    CapturedFrameBacking::PooledDmaBuf {
                        image: slot.exported.image,
                        image_view: Some(slot.exported.view),
                        vk_format: slot.exported.vk_format,
                        swap_rb: slot.swap_rb,
                        flip_y,
                        lease: Some(CaptureSlotLease::new(
                            slot_idx,
                            Arc::clone(&slot.in_use),
                            Some(Arc::clone(&self.wake_fd)),
                        )),
                        _keepalive: Some(Arc::clone(&slot.exported)),
                    }
                }
                ExtBufferPool::Shm { slot } => CapturedFrameBacking::CpuPixels {
                    pixels: slot.copy_pixels(),
                    stride_bytes: slot.stride,
                    vk_format: slot.vk_format,
                    swap_rb: slot.swap_rb,
                    flip_y,
                },
            };

            let frame = CapturedDesktopFrame {
                tier: DesktopCaptureTier::ExtImageCopyCapture,
                width,
                height,
                timestamp_ns,
                damage_rects,
                backing,
            };
            // 推入容量为 1 的最新帧通道（若旧帧尚未被编码线程取走，自动弹出并立即归还槽位），
            // 随后立即进入下一轮循环挂出下一帧采集请求。
            mailbox.push_latest(frame);
        }
        mailbox.close();
    }
}

impl Drop for ExtWaylandSession {
    fn drop(&mut self) {
        if let Some(frame) = self.cursor_frame.take() {
            frame.destroy();
        }
        self.cursor_shm = None;
        if let Some(cap) = self.cursor_capture_session.take() {
            cap.destroy();
        }
        if let Some(cs) = self.cursor_session.take() {
            cs.destroy();
        }
        if let Some(pointer) = self.state.pointer.take() {
            pointer.release();
        }
        if let Some(seat) = self.seat.take() {
            seat.release();
        }
        if let Some(frame) = self.active_frame.take() {
            frame.destroy();
        }
        self.pool = None;
        self.session.destroy();
        self.source.destroy();
        self.capture_mgr.destroy();
        self.source_mgr.destroy();
        if let Some(dmabuf) = self.dmabuf.take() {
            dmabuf.destroy();
        }
        let _ = self.conn.flush();
    }
}

/// 第一优先级 `ext-image-copy-capture-v1` 独立采集线程封装：
/// 3 槽 DMA-BUF + 容量为 1 的最新帧通道，使合成器抓帧与 GPU 预处理/硬件编码完全并行。
struct ExtImageCopyCaptureBackend {
    mailbox: Arc<LatestMailbox<CapturedDesktopFrame>>,
    stop_flag: Arc<AtomicBool>,
    desired_paint_cursors: Arc<AtomicBool>,
    wake_fd: Arc<WakeEventFd>,
    worker: Option<JoinHandle<()>>,
}

impl ExtImageCopyCaptureBackend {
    fn open(
        ctx: Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
    ) -> Result<Self, DesktopCaptureError> {
        let conn = Connection::connect_to_env()
            .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))?;
        Self::open_with_connection(conn, ctx, config)
    }

    fn open_with_connection(
        conn: Connection,
        ctx: Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
    ) -> Result<Self, DesktopCaptureError> {
        let wake_fd = Arc::new(WakeEventFd::new()?);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let desired_paint_cursors = Arc::new(AtomicBool::new(config.paint_cursors));
        let mailbox = Arc::new(LatestMailbox::<CapturedDesktopFrame>::new());
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), DesktopCaptureError>>(1);

        let config_owned = config.clone();
        let wake_bg = Arc::clone(&wake_fd);
        let stop_bg = Arc::clone(&stop_flag);
        let paint_bg = Arc::clone(&desired_paint_cursors);
        let mailbox_bg = Arc::clone(&mailbox);

        let worker = thread::Builder::new()
            .name("pico-wl-ext-cap".to_owned())
            .spawn(move || {
                match ExtWaylandSession::open_with_connection(conn, ctx, &config_owned, wake_bg) {
                    Ok(mut session) => {
                        let _ = ready_tx.send(Ok(()));
                        session.run_capture_loop(&stop_bg, &paint_bg, &mailbox_bg);
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                    }
                }
            })
            .map_err(|e| {
                DesktopCaptureError::CaptureFailed(format!(
                    "failed to spawn Wayland ext-image-copy-capture thread: {e}"
                ))
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                mailbox,
                stop_flag,
                desired_paint_cursors,
                wake_fd,
                worker: Some(worker),
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                let _ = worker.join();
                Err(DesktopCaptureError::CaptureFailed(
                    "Wayland ext-image-copy-capture thread exited before initialization".to_owned(),
                ))
            }
        }
    }

    fn set_paint_cursors(&mut self, paint_cursors: bool) {
        if self
            .desired_paint_cursors
            .swap(paint_cursors, Ordering::AcqRel)
            != paint_cursors
        {
            self.wake_fd.signal();
        }
    }

    fn capture_next_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<CapturedDesktopFrame>, DesktopCaptureError> {
        self.mailbox.recv_timeout(timeout)
    }
}

impl Drop for ExtImageCopyCaptureBackend {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.wake_fd.signal();
        self.mailbox.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

// =============================================================================
// 第二优先级：原生 Wayland `zwlr-screencopy-v1`（优先 `linux_dmabuf`，回退 `wl_shm`）
// =============================================================================

#[derive(Default)]
struct WlrFrameState {
    shm_offer: Option<(wl_shm::Format, u32, u32, u32)>,
    dmabuf_offer: Option<(u32, u32, u32)>,
    buffer_done: bool,
    y_invert: bool,
    damage: Vec<DamageRect>,
    ready_ts: Option<MonotonicNs>,
    failed: bool,
}

struct WlrCaptureState {
    outputs: Vec<WaylandOutputEntry>,
    frame: WlrFrameState,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WlrCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, usize> for WlrCaptureState {
    fn event(
        state: &mut Self,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        data: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(entry) = state.outputs.get_mut(*data)
        {
            entry.name = Some(name);
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for WlrCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm::WlShm,
        _event: wl_shm::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for WlrCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm_pool::WlShmPool,
        _event: wl_shm_pool::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for WlrCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for WlrCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        _event: zwp_linux_dmabuf_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, ()> for WlrCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        _event: zwp_linux_buffer_params_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, ()> for WlrCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
        _event: zwlr_screencopy_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for WlrCaptureState {
    fn event(
        state: &mut Self,
        _proxy: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        match event {
            Event::Buffer {
                format: WEnum::Value(fmt),
                width,
                height,
                stride,
            } => {
                state.frame.shm_offer = Some((fmt, width, height, stride));
            }
            Event::LinuxDmabuf {
                format,
                width,
                height,
            } => {
                state.frame.dmabuf_offer = Some((format, width, height));
            }
            Event::BufferDone => {
                state.frame.buffer_done = true;
            }
            Event::Flags {
                flags: WEnum::Value(f),
            } => {
                state.frame.y_invert = f.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
            }
            Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                if width > 0 && height > 0 {
                    state.frame.damage.push(DamageRect {
                        x: x as i32,
                        y: y as i32,
                        width,
                        height,
                    });
                }
            }
            Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                state.frame.ready_ts =
                    Some(combine_wayland_monotonic_ns(tv_sec_hi, tv_sec_lo, tv_nsec));
            }
            Event::Failed => {
                state.frame.failed = true;
            }
            _ => {}
        }
    }
}

struct WlrScreencopyBackend {
    ctx: Arc<VulkanGpuContext>,
    conn: Connection,
    queue: EventQueue<WlrCaptureState>,
    state: WlrCaptureState,
    manager: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    manager_version: u32,
    selected_output: wl_output::WlOutput,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    shm: Option<wl_shm::WlShm>,
    paint_cursors: bool,
    cached_dmabuf: Option<(u32, DmaBufCaptureSlot)>,
    cached_shm: Option<(wl_shm::Format, ShmBufferSlot)>,
}

impl WlrScreencopyBackend {
    fn open(
        ctx: Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
    ) -> Result<Self, DesktopCaptureError> {
        let conn = Connection::connect_to_env()
            .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))?;
        Self::open_with_connection(conn, ctx, config)
    }

    fn open_with_connection(
        conn: Connection,
        ctx: Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
    ) -> Result<Self, DesktopCaptureError> {
        let (globals, mut queue) = registry_queue_init::<WlrCaptureState>(&conn)
            .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))?;
        let qh = queue.handle();

        let manager = globals
            .bind::<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, _, _>(&qh, 1..=3, ())
            .map_err(|e| {
                DesktopCaptureError::WaylandUnavailable(format!(
                    "missing zwlr_screencopy_manager_v1: {e}"
                ))
            })?;
        let manager_version = manager.version();
        let dmabuf = globals
            .bind::<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, _, _>(&qh, 2..=6, ())
            .ok();
        let shm = globals.bind::<wl_shm::WlShm, _, _>(&qh, 1..=2, ()).ok();

        let mut outputs = Vec::new();
        globals.contents().with_list(|list| {
            for global in list {
                if global.interface == "wl_output" {
                    let idx = outputs.len();
                    let ver = global.version.min(4);
                    let output = globals.registry().bind::<wl_output::WlOutput, _, _>(
                        global.name,
                        ver,
                        &qh,
                        idx,
                    );
                    outputs.push(WaylandOutputEntry { output, name: None });
                }
            }
        });
        if outputs.is_empty() {
            return Err(DesktopCaptureError::NoOutput(
                "Wayland compositor advertised no wl_output".to_owned(),
            ));
        }

        let mut state = WlrCaptureState {
            outputs,
            frame: WlrFrameState::default(),
        };
        queue
            .roundtrip(&mut state)
            .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))?;

        let selected_output = if let Some(target_name) = config.connector_name.as_deref() {
            let matched = state
                .outputs
                .iter()
                .find(|o| o.name.as_deref() == Some(target_name))
                .map(|o| o.output.clone());
            if config.strict_connector_match {
                matched.ok_or_else(|| {
                    DesktopCaptureError::NoOutput(format!(
                        "target Wayland output '{target_name}' not found"
                    ))
                })?
            } else {
                matched
                    .or_else(|| state.outputs.first().map(|o| o.output.clone()))
                    .ok_or_else(|| {
                        DesktopCaptureError::NoOutput("no bindable wl_output found".to_owned())
                    })?
            }
        } else {
            state
                .outputs
                .first()
                .map(|o| o.output.clone())
                .ok_or_else(|| {
                    DesktopCaptureError::NoOutput("no bindable wl_output found".to_owned())
                })?
        };

        Ok(Self {
            ctx,
            conn,
            queue,
            state,
            manager,
            manager_version,
            selected_output,
            dmabuf,
            shm,
            paint_cursors: config.paint_cursors,
            cached_dmabuf: None,
            cached_shm: None,
        })
    }

    fn capture_next_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<CapturedDesktopFrame>, DesktopCaptureError> {
        let deadline = Instant::now() + timeout;
        self.state.frame = WlrFrameState::default();
        let qh = self.queue.handle();

        let frame = self.manager.capture_output(
            i32::from(self.paint_cursors),
            &self.selected_output,
            &qh,
            (),
        );

        let expect_buffer_done = self.manager_version >= 3;
        while !self.state.frame.failed {
            let ready_for_copy = if expect_buffer_done {
                self.state.frame.buffer_done
            } else {
                self.state.frame.shm_offer.is_some()
            };
            if ready_for_copy {
                break;
            }
            if !dispatch_wayland_with_timeout(
                &self.conn,
                &mut self.queue,
                &mut self.state,
                deadline,
                |s| {
                    s.frame.failed
                        || if expect_buffer_done {
                            s.frame.buffer_done
                        } else {
                            s.frame.shm_offer.is_some()
                        }
                },
            )? {
                frame.destroy();
                return Ok(None);
            }
        }
        if self.state.frame.failed {
            frame.destroy();
            return Err(DesktopCaptureError::CaptureFailed(
                "zwlr-screencopy-v1 negotiation failed".to_owned(),
            ));
        }

        // 优先走 linux_dmabuf 零拷贝；若不满足则自动回退 wl_shm
        let mut using_dmabuf = false;
        if let (Some((fourcc_code, w, h)), Some(dmabuf)) =
            (self.state.frame.dmabuf_offer, self.dmabuf.as_ref())
            && self.ctx.supports_dma_buf_modifier()
            && let Some((vk_fmt, swap_rb)) = map_drm_fourcc_to_vk_format(fourcc_code)
        {
            let reuse = self.cached_dmabuf.as_ref().is_some_and(|(f, s)| {
                *f == fourcc_code
                    && s.exported.width == w
                    && s.exported.height == h
                    && !s.in_use.load(Ordering::Acquire)
            });
            if !reuse {
                self.cached_dmabuf = None;
                if let Ok(exported) = self.ctx.allocate_exportable_dmabuf_image(w, h, vk_fmt, &[]) {
                    let exported = Arc::new(exported);
                    let wl_buffer = create_dmabuf_wl_buffer(dmabuf, &qh, &exported, fourcc_code);
                    self.cached_dmabuf = Some((
                        fourcc_code,
                        DmaBufCaptureSlot {
                            exported,
                            wl_buffer,
                            swap_rb,
                            in_use: Arc::new(AtomicBool::new(false)),
                            ever_captured: false,
                        },
                    ));
                }
            }
            if let Some((_, slot)) = self.cached_dmabuf.as_mut() {
                slot.in_use.store(true, Ordering::Release);
                frame.copy(&slot.wl_buffer);
                using_dmabuf = true;
            }
        }

        if !using_dmabuf {
            let Some((shm_fmt, w, h, stride)) = self.state.frame.shm_offer else {
                frame.destroy();
                return Err(DesktopCaptureError::CaptureFailed(
                    "zwlr-screencopy-v1 offered no usable DMA-BUF or wl_shm format".to_owned(),
                ));
            };
            let Some(shm) = self.shm.as_ref() else {
                frame.destroy();
                return Err(DesktopCaptureError::WaylandUnavailable(
                    "missing wl_shm global object".to_owned(),
                ));
            };
            let reuse = self.cached_shm.as_ref().is_some_and(|(f, s)| {
                *f == shm_fmt && s.width == w && s.height == h && s.stride == stride
            });
            if !reuse {
                self.cached_shm = None;
                let slot = ShmBufferSlot::create(shm, &qh, w, h, stride, shm_fmt)?;
                self.cached_shm = Some((shm_fmt, slot));
            }
            let (_, slot) = self.cached_shm.as_ref().expect("shm slot created");
            frame.copy(&slot.buffer);
        }

        while self.state.frame.ready_ts.is_none() && !self.state.frame.failed {
            if !dispatch_wayland_with_timeout(
                &self.conn,
                &mut self.queue,
                &mut self.state,
                deadline,
                |s| s.frame.ready_ts.is_some() || s.frame.failed,
            )? {
                frame.destroy();
                if using_dmabuf && let Some((_, slot)) = self.cached_dmabuf.as_ref() {
                    slot.in_use.store(false, Ordering::Release);
                }
                return Ok(None);
            }
        }
        frame.destroy();

        if self.state.frame.failed {
            if using_dmabuf && let Some((_, slot)) = self.cached_dmabuf.as_ref() {
                slot.in_use.store(false, Ordering::Release);
            }
            return Err(DesktopCaptureError::CaptureFailed(
                "zwlr-screencopy-v1 copy failed".to_owned(),
            ));
        }

        let timestamp_ns = self.state.frame.ready_ts.unwrap_or_else(MonotonicNs::now);
        let flip_y = self.state.frame.y_invert;
        let damage_rects = std::mem::take(&mut self.state.frame.damage);

        if using_dmabuf {
            let (_, slot) = self.cached_dmabuf.as_mut().expect("dmabuf slot");
            slot.ever_captured = true;
            Ok(Some(CapturedDesktopFrame {
                tier: DesktopCaptureTier::WlrScreencopy,
                width: slot.exported.width,
                height: slot.exported.height,
                timestamp_ns,
                damage_rects,
                backing: CapturedFrameBacking::PooledDmaBuf {
                    image: slot.exported.image,
                    image_view: Some(slot.exported.view),
                    vk_format: slot.exported.vk_format,
                    swap_rb: slot.swap_rb,
                    flip_y,
                    lease: Some(CaptureSlotLease::new(0, Arc::clone(&slot.in_use), None)),
                    _keepalive: Some(Arc::clone(&slot.exported)),
                },
            }))
        } else {
            let (_, slot) = self.cached_shm.as_ref().expect("shm slot");
            Ok(Some(CapturedDesktopFrame {
                tier: DesktopCaptureTier::WlrScreencopy,
                width: slot.width,
                height: slot.height,
                timestamp_ns,
                damage_rects,
                backing: CapturedFrameBacking::CpuPixels {
                    pixels: slot.copy_pixels(),
                    stride_bytes: slot.stride,
                    vk_format: slot.vk_format,
                    swap_rb: slot.swap_rb,
                    flip_y,
                },
            }))
        }
    }
}

impl Drop for WlrScreencopyBackend {
    fn drop(&mut self) {
        self.cached_dmabuf = None;
        self.cached_shm = None;
        self.manager.destroy();
        if let Some(dmabuf) = self.dmabuf.take() {
            dmabuf.destroy();
        }
        let _ = self.conn.flush();
    }
}

// =============================================================================
// 第三优先级：XDG Desktop Portal `ScreenCast` (`zbus`) + PipeWire (`pipewire 0.10`)
// =============================================================================

/// 维持创建 XDG Desktop Portal `ScreenCast` 会话的**原 `zbus::Connection`** 存活，
/// 并在 `Drop` 时在同一条 D-Bus 连接（同一 `unique_name` 发送者）上调用 `org.freedesktop.portal.Session.Close`，
/// 彻底避免建连线程提前销毁原 D-Bus 连接导致会话异常中断或跨连接 `Session.Close` 失败。
struct PortalSessionGuard {
    close_tx: Option<tokio::sync::oneshot::Sender<()>>,
    closed_rx: Option<mpsc::Receiver<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for PortalSessionGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.close_tx.take() {
            let _ = tx.send(());
        }
        let closed_in_time = self
            .closed_rx
            .take()
            .is_some_and(|rx| rx.recv_timeout(Duration::from_millis(2500)).is_ok());
        if closed_in_time && let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct PortalSessionInfo {
    guard: PortalSessionGuard,
    node_id: u32,
    pw_fd: OwnedFd,
}

enum PipeWireVideoSample {
    DmaBuf {
        fd: OwnedFd,
        format_epoch: u64,
        width: u32,
        height: u32,
        vk_format: vk::Format,
        swap_rb: bool,
        modifier: u64,
        stride: u32,
        offset: u32,
        timestamp_ns: MonotonicNs,
    },
    CpuPixels {
        pixels: Vec<u8>,
        width: u32,
        height: u32,
        stride_bytes: u32,
        vk_format: vk::Format,
        swap_rb: bool,
        timestamp_ns: MonotonicNs,
    },
}

/// Portal 非交互步骤（`CreateSession` / `SelectSources`）等待 `Request::Response` 的超时保护。
const PORTAL_NON_INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// Portal 可能弹窗的交互步骤（`Start`）等待 `Request::Response` 的超时保护。
const PORTAL_INTERACTIVE_START_TIMEOUT: Duration = Duration::from_secs(60);

/// Select a single valid XDG ScreenCast `cursor_mode` supported by `available_modes`
/// (`1 = Hidden`, `2 = Embedded`, `4 = Metadata`) aligned with `paint_cursors` and cursor observation.
pub const fn select_portal_cursor_mode(
    available_modes: u32,
    paint_cursors: bool,
    has_cursor_observer: bool,
) -> u32 {
    const HIDDEN: u32 = 1;
    const EMBEDDED: u32 = 2;
    const METADATA: u32 = 4;

    if !paint_cursors {
        if has_cursor_observer && (available_modes & METADATA) != 0 {
            return METADATA;
        }
        if (available_modes & HIDDEN) != 0 {
            return HIDDEN;
        }
        if (available_modes & METADATA) != 0 {
            return METADATA;
        }
        return EMBEDDED;
    }

    // `paint_cursors == true`: keep cursor embedded in the video stream so physical mouse
    // never disappears when the headset is not rendering an overlay cursor.
    if (available_modes & EMBEDDED) != 0 {
        return EMBEDDED;
    }
    if has_cursor_observer && (available_modes & METADATA) != 0 {
        return METADATA;
    }
    if (available_modes & HIDDEN) != 0 {
        return HIDDEN;
    }
    EMBEDDED
}

fn open_portal_screencast_session(
    paint_cursors: bool,
    has_cursor_observer: bool,
    token_store: Option<&RestoreTokenStore>,
) -> Result<PortalSessionInfo, DesktopCaptureError> {
    open_portal_screencast_session_with_bus_address(
        None,
        paint_cursors,
        has_cursor_observer,
        token_store,
    )
}

fn open_portal_screencast_session_with_bus_address(
    bus_address: Option<String>,
    paint_cursors: bool,
    has_cursor_observer: bool,
    token_store: Option<&RestoreTokenStore>,
) -> Result<PortalSessionInfo, DesktopCaptureError> {
    let token_store_cloned = token_store.cloned();
    let (open_tx, open_rx) = mpsc::sync_channel::<Result<(u32, OwnedFd), DesktopCaptureError>>(1);
    let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
    let (closed_tx, closed_rx) = mpsc::sync_channel::<()>(1);

    let worker = thread::Builder::new()
        .name("pico-portal-sc".to_owned())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = open_tx.send(Err(DesktopCaptureError::Portal(format!(
                        "failed to create Portal async runtime: {e}"
                    ))));
                    return;
                }
            };
            rt.block_on(async move {
                let builder_res = match bus_address.as_deref() {
                    Some(addr) => zbus::connection::Builder::address(addr),
                    None => zbus::connection::Builder::session(),
                };
                let conn = match builder_res
                    .map_err(|e| DesktopCaptureError::Portal(e.to_string()))
                    .map(|b| b.method_timeout(PORTAL_NON_INTERACTIVE_TIMEOUT))
                {
                    Ok(builder) => match builder.build().await {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = open_tx.send(Err(DesktopCaptureError::Portal(format!(
                                "failed to connect to user session D-Bus: {e}"
                            ))));
                            return;
                        }
                    },
                    Err(err) => {
                        let _ = open_tx.send(Err(err));
                        return;
                    }
                };

                match open_portal_screencast_on_connection(
                    &conn,
                    Some("org.freedesktop.portal.Desktop"),
                    paint_cursors,
                    has_cursor_observer,
                    token_store_cloned.as_ref(),
                )
                .await
                {
                    Ok((session_handle, node_id, pw_fd)) => {
                        if open_tx.send(Ok((node_id, pw_fd))).is_ok() {
                            let _ = close_rx.await;
                        }
                        close_portal_session_on_connection(
                            &conn,
                            Some("org.freedesktop.portal.Desktop"),
                            &session_handle,
                        )
                        .await;
                        let _ = closed_tx.send(());
                    }
                    Err(err) => {
                        let _ = open_tx.send(Err(err));
                    }
                }
            });
        })
        .map_err(|e| DesktopCaptureError::Portal(format!("failed to spawn Portal thread: {e}")))?;

    match open_rx.recv() {
        Ok(Ok((node_id, pw_fd))) => Ok(PortalSessionInfo {
            guard: PortalSessionGuard {
                close_tx: Some(close_tx),
                closed_rx: Some(closed_rx),
                worker: Some(worker),
            },
            node_id,
            pw_fd,
        }),
        Ok(Err(err)) => {
            let _ = worker.join();
            Err(err)
        }
        Err(_) => {
            let _ = worker.join();
            Err(DesktopCaptureError::Portal(
                "Portal thread terminated abnormally".to_owned(),
            ))
        }
    }
}

fn make_portal_token(prefix: &str) -> String {
    let nanos = MonotonicNs::now().as_ns();
    format!("{prefix}_{}_{}", std::process::id(), nanos)
}

/// 按 XDG Desktop Portal `org.freedesktop.portal.Request` 规范，根据连接 `unique_name` 与
/// `handle_token` 推导预订阅对象路径 `/org/freedesktop/portal/desktop/request/<sender>/<token>`。
pub fn portal_request_path_for_sender(unique_name: &str, token: &str) -> String {
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    format!("/org/freedesktop/portal/desktop/request/{sender}/{token}")
}

fn portal_request_path_from_conn(
    conn: &zbus::Connection,
    token: &str,
) -> Result<String, DesktopCaptureError> {
    let unique = conn.unique_name().ok_or_else(|| {
        DesktopCaptureError::Portal("D-Bus connection has no unique name".to_owned())
    })?;
    Ok(portal_request_path_for_sender(unique.as_str(), token))
}

enum PortalResponseSubscription<'a> {
    BusSignal(Box<zbus::proxy::SignalStream<'a>>),
    P2pRule(Box<zbus::MessageStream>),
}

impl PortalResponseSubscription<'_> {
    async fn next_message(&mut self) -> Option<zbus::Message> {
        use zbus::export::futures_core::Stream as _;
        match self {
            Self::BusSignal(stream) => {
                std::future::poll_fn(|cx| std::pin::Pin::new(stream.as_mut()).poll_next(cx)).await
            }
            Self::P2pRule(stream) => loop {
                let next =
                    std::future::poll_fn(|cx| std::pin::Pin::new(stream.as_mut()).poll_next(cx))
                        .await?;
                if let Ok(msg) = next {
                    return Some(msg);
                }
            },
        }
    }
}

async fn subscribe_portal_response<'a>(
    conn: &'a zbus::Connection,
    destination: Option<&'a str>,
    request_path: &str,
) -> Result<PortalResponseSubscription<'a>, DesktopCaptureError> {
    if let Some(dest) = destination {
        let proxy = zbus::Proxy::new(
            conn,
            dest,
            request_path.to_owned(),
            "org.freedesktop.portal.Request",
        )
        .await
        .map_err(|e| DesktopCaptureError::Portal(format!("failed to create Request proxy: {e}")))?;
        let signals = proxy.receive_signal("Response").await.map_err(|e| {
            DesktopCaptureError::Portal(format!("failed to pre-subscribe Request.Response: {e}"))
        })?;
        Ok(PortalResponseSubscription::BusSignal(Box::new(signals)))
    } else {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .path(request_path)
            .map_err(|e| {
                DesktopCaptureError::Portal(format!("failed to build Request path match rule: {e}"))
            })?
            .interface("org.freedesktop.portal.Request")
            .map_err(|e| {
                DesktopCaptureError::Portal(format!(
                    "failed to build Request interface match rule: {e}"
                ))
            })?
            .member("Response")
            .map_err(|e| {
                DesktopCaptureError::Portal(format!(
                    "failed to build Response signal match rule: {e}"
                ))
            })?
            .build();
        let stream = zbus::MessageStream::for_match_rule(rule, conn, Some(4))
            .await
            .map_err(|e| {
                DesktopCaptureError::Portal(format!(
                    "failed to pre-subscribe P2P Request.Response: {e}"
                ))
            })?;
        Ok(PortalResponseSubscription::P2pRule(Box::new(stream)))
    }
}

fn parse_portal_response_message(
    msg: zbus::Message,
) -> Result<HashMap<String, OwnedValue>, DesktopCaptureError> {
    let (response_code, results): (u32, HashMap<String, OwnedValue>) =
        msg.body().deserialize().map_err(|e| {
            DesktopCaptureError::Portal(format!("failed to parse Portal Response: {e}"))
        })?;
    if response_code != 0 {
        return Err(DesktopCaptureError::Portal(format!(
            "Portal ScreenCast request denied or cancelled (response={response_code})"
        )));
    }
    Ok(results)
}

/// 严格按 XDG Desktop Portal 规范执行「先预订阅 `Request::Response` → 再发方法调用 → 限时等待响应」：
/// - 防止服务端在方法返回前立即发出 `Response` 信号导致的漏信号挂死；
/// - 若旧版 Portal 返回的 `OwnedObjectPath` 与预期路径不同，补充订阅实际路径并同时监听；
/// - 强制使用 `tokio::time::timeout` 保护，超时明确返回 `DesktopCaptureError::Portal`。
pub async fn call_portal_request_with_presubscribe<F, Fut>(
    conn: &zbus::Connection,
    destination: Option<&str>,
    expected_request_path: &str,
    response_timeout: Duration,
    invoke_call: F,
) -> Result<HashMap<String, OwnedValue>, DesktopCaptureError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<OwnedObjectPath, DesktopCaptureError>>,
{
    let mut pre_sub = subscribe_portal_response(conn, destination, expected_request_path).await?;
    let actual_handle = invoke_call().await?;

    let msg_opt = if actual_handle.as_str() == expected_request_path {
        tokio::time::timeout(response_timeout, pre_sub.next_message())
            .await
            .map_err(|_| {
                DesktopCaptureError::Portal(format!(
                    "timed out waiting for Portal Request.Response ({response_timeout:?}, path={expected_request_path})"
                ))
            })?
    } else {
        let mut alt_sub =
            subscribe_portal_response(conn, destination, actual_handle.as_str()).await?;
        tokio::time::timeout(response_timeout, async {
            tokio::select! {
                msg = pre_sub.next_message() => msg,
                msg = alt_sub.next_message() => msg,
            }
        })
        .await
        .map_err(|_| {
            DesktopCaptureError::Portal(format!(
                "timed out waiting for Portal Request.Response ({response_timeout:?}, actual={actual_handle})"
            ))
        })?
    };

    let msg = msg_opt.ok_or_else(|| {
        DesktopCaptureError::Portal("Portal Request.Response signal stream closed".to_owned())
    })?;
    parse_portal_response_message(msg)
}

async fn close_portal_session_on_connection(
    conn: &zbus::Connection,
    destination: Option<&str>,
    session_handle: &OwnedObjectPath,
) {
    let close_fut = async {
        let mut builder = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
            .path(session_handle.clone())
            .ok()?
            .interface("org.freedesktop.portal.Session")
            .ok()?;
        if let Some(dest) = destination {
            builder = builder.destination(dest).ok()?;
        }
        let proxy = builder.build().await.ok()?;
        let _: Result<(), _> = proxy.call("Close", &()).await;
        Some(())
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), close_fut).await;
}

async fn open_portal_screencast_on_connection(
    conn: &zbus::Connection,
    destination: Option<&str>,
    paint_cursors: bool,
    has_cursor_observer: bool,
    token_store: Option<&RestoreTokenStore>,
) -> Result<(OwnedObjectPath, u32, OwnedFd), DesktopCaptureError> {
    let mut sc_builder = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .path("/org/freedesktop/portal/desktop")
        .map_err(|e| DesktopCaptureError::Portal(format!("invalid ScreenCast path: {e}")))?
        .interface("org.freedesktop.portal.ScreenCast")
        .map_err(|e| DesktopCaptureError::Portal(format!("invalid ScreenCast interface: {e}")))?;
    if let Some(dest) = destination {
        sc_builder = sc_builder
            .destination(dest)
            .map_err(|e| DesktopCaptureError::Portal(format!("invalid ScreenCast dest: {e}")))?;
    }
    let sc = sc_builder.build().await.map_err(|e| {
        DesktopCaptureError::Portal(format!("failed to create ScreenCast proxy: {e}"))
    })?;

    // 1) CreateSession（先预订阅预期 Request 路径，再发起 D-Bus 调用）
    let create_req_tok = make_portal_token("pico_create");
    let session_tok = make_portal_token("pico_sess");
    let create_req_path = if destination.is_some() {
        portal_request_path_from_conn(conn, &create_req_tok)?
    } else {
        portal_request_path_for_sender("p2p", &create_req_tok)
    };
    let create_res = call_portal_request_with_presubscribe(
        conn,
        destination,
        &create_req_path,
        PORTAL_NON_INTERACTIVE_TIMEOUT,
        || async {
            let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
            create_opts.insert("handle_token", Value::from(create_req_tok.as_str()));
            create_opts.insert("session_handle_token", Value::from(session_tok.as_str()));
            sc.call("CreateSession", &(create_opts,))
                .await
                .map_err(|e| DesktopCaptureError::Portal(format!("CreateSession failed: {e}")))
        },
    )
    .await?;
    let session_str: String = create_res
        .get("session_handle")
        .and_then(|v| v.downcast_ref::<String>().ok())
        .ok_or_else(|| {
            DesktopCaptureError::Portal("CreateSession returned no session_handle".to_owned())
        })?;
    let session_handle = OwnedObjectPath::try_from(session_str)
        .map_err(|e| DesktopCaptureError::Portal(format!("invalid session_handle: {e}")))?;

    let post_create: Result<(u32, OwnedFd), DesktopCaptureError> = async {
        let available_cursor_modes = sc
            .get_property::<u32>("AvailableCursorModes")
            .await
            .unwrap_or(2u32);
        let selected_cursor_mode =
            select_portal_cursor_mode(available_cursor_modes, paint_cursors, has_cursor_observer);

        // 2) SelectSources（先预订阅预期 Request 路径，再发起调用；支持 restore_token 与 cursor_mode）
        let sel_req_tok = make_portal_token("pico_sel");
        let sel_req_path = if destination.is_some() {
            portal_request_path_from_conn(conn, &sel_req_tok)?
        } else {
            portal_request_path_for_sender("p2p", &sel_req_tok)
        };
        let restored = token_store.and_then(RestoreTokenStore::load);
        let _ = call_portal_request_with_presubscribe(
            conn,
            destination,
            &sel_req_path,
            PORTAL_NON_INTERACTIVE_TIMEOUT,
            || async {
                let mut sel_opts: HashMap<&str, Value<'_>> = HashMap::new();
                sel_opts.insert("handle_token", Value::from(sel_req_tok.as_str()));
                sel_opts.insert("types", Value::from(1u32)); // 1 = MONITOR
                sel_opts.insert("multiple", Value::from(false));
                sel_opts.insert("cursor_mode", Value::from(selected_cursor_mode));
                sel_opts.insert("persist_mode", Value::from(2u32)); // 2 = Persistent until explicitly revoked
                if let Some(tok) = restored.as_deref() {
                    sel_opts.insert("restore_token", Value::from(tok));
                }
                sc.call("SelectSources", &(&session_handle, sel_opts))
                    .await
                    .map_err(|e| DesktopCaptureError::Portal(format!("SelectSources failed: {e}")))
            },
        )
        .await?;

        // 3) Start（先预订阅预期 Request 路径，允许最长 60s 交互选择超时保护）
        let start_req_tok = make_portal_token("pico_start");
        let start_req_path = if destination.is_some() {
            portal_request_path_from_conn(conn, &start_req_tok)?
        } else {
            portal_request_path_for_sender("p2p", &start_req_tok)
        };
        let start_res = call_portal_request_with_presubscribe(
            conn,
            destination,
            &start_req_path,
            PORTAL_INTERACTIVE_START_TIMEOUT,
            || async {
                let mut start_opts: HashMap<&str, Value<'_>> = HashMap::new();
                start_opts.insert("handle_token", Value::from(start_req_tok.as_str()));
                sc.call("Start", &(&session_handle, "", start_opts))
                    .await
                    .map_err(|e| DesktopCaptureError::Portal(format!("Start failed: {e}")))
            },
        )
        .await?;

        if let (Some(store), Some(new_tok)) = (
            token_store,
            start_res
                .get("restore_token")
                .and_then(|v| v.downcast_ref::<String>().ok()),
        ) {
            let _ = store.save(&new_tok);
        }

        let streams: Vec<(u32, HashMap<String, OwnedValue>)> = start_res
            .get("streams")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(v).ok())
            .ok_or_else(|| {
                DesktopCaptureError::Portal("Start returned no valid streams list".to_owned())
            })?;
        let node_id = streams.first().map(|(id, _)| *id).ok_or_else(|| {
            DesktopCaptureError::Portal("Portal Start returned empty streams".to_owned())
        })?;

        // 4) OpenPipeWireRemote
        let open_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let zfd: zbus::zvariant::OwnedFd = sc
            .call("OpenPipeWireRemote", &(&session_handle, open_opts))
            .await
            .map_err(|e| DesktopCaptureError::Portal(format!("OpenPipeWireRemote failed: {e}")))?;
        let pw_fd: OwnedFd = zfd.into();
        Ok((node_id, pw_fd))
    }
    .await;

    match post_create {
        Ok((node_id, pw_fd)) => Ok((session_handle, node_id, pw_fd)),
        Err(err) => {
            close_portal_session_on_connection(conn, destination, &session_handle).await;
            Err(err)
        }
    }
}

fn map_spa_video_format_to_vk(fmt: VideoFormat) -> Option<(vk::Format, bool)> {
    match fmt {
        VideoFormat::BGRx | VideoFormat::BGRA => Some((vk::Format::B8G8R8A8_UNORM, false)),
        VideoFormat::RGBx | VideoFormat::RGBA => Some((vk::Format::R8G8B8A8_UNORM, false)),
        _ => None,
    }
}

/// PipeWire 单格式 DMA-BUF 修饰符报价项（用于按优先级构造 `SPA_PARAM_EnumFormat`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipeWireFormatOffer {
    pub format: VideoFormat,
    pub modifiers: Vec<u64>,
}

/// PipeWire `param_changed(SPA_PARAM_Format)` 解析结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedPipeWireVideoFormat {
    pub spa_format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub vk_format: vk::Format,
    pub swap_rb: bool,
    /// `Some(modifier)` 表示已协商 DMA-BUF 修饰符（含 `DONT_FIXATE` 阶段的首选值），
    /// `None` 表示当前为 SHM / 内存帧格式。
    pub negotiated_modifier: Option<u64>,
    /// `true` 表示服务端仍在 `SPA_POD_PROP_FLAG_DONT_FIXATE` 协商阶段，客户端应回传固定化 modifier。
    pub needs_modifier_fixation: bool,
}

fn build_single_pipewire_format_pod(
    format_prop: pw::spa::pod::Property,
    modifier_prop: Option<pw::spa::pod::Property>,
) -> Result<Vec<u8>, DesktopCaptureError> {
    let mut properties = vec![
        pw::spa::pod::Property {
            key: pw::spa::param::format::FormatProperties::MediaType.as_raw(),
            flags: pw::spa::pod::PropertyFlags::empty(),
            value: pw::spa::pod::Value::Id(pw::spa::utils::Id(
                pw::spa::param::format::MediaType::Video.as_raw(),
            )),
        },
        pw::spa::pod::Property {
            key: pw::spa::param::format::FormatProperties::MediaSubtype.as_raw(),
            flags: pw::spa::pod::PropertyFlags::empty(),
            value: pw::spa::pod::Value::Id(pw::spa::utils::Id(
                pw::spa::param::format::MediaSubtype::Raw.as_raw(),
            )),
        },
        format_prop,
    ];
    if let Some(m) = modifier_prop {
        properties.push(m);
    }
    properties.push(pw::spa::pod::Property {
        key: pw::spa::param::format::FormatProperties::VideoSize.as_raw(),
        flags: pw::spa::pod::PropertyFlags::empty(),
        value: pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Rectangle(
            pw::spa::utils::Choice(
                pw::spa::utils::ChoiceFlags::empty(),
                pw::spa::utils::ChoiceEnum::Range {
                    default: Rectangle {
                        width: 1920,
                        height: 1080,
                    },
                    min: Rectangle {
                        width: 16,
                        height: 16,
                    },
                    max: Rectangle {
                        width: 7680,
                        height: 4320,
                    },
                },
            ),
        )),
    });
    properties.push(pw::spa::pod::Property {
        key: pw::spa::param::format::FormatProperties::VideoFramerate.as_raw(),
        flags: pw::spa::pod::PropertyFlags::empty(),
        value: pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Fraction(
            pw::spa::utils::Choice(
                pw::spa::utils::ChoiceFlags::empty(),
                pw::spa::utils::ChoiceEnum::Range {
                    default: Fraction { num: 60, denom: 1 },
                    min: Fraction { num: 0, denom: 1 },
                    max: Fraction { num: 240, denom: 1 },
                },
            ),
        )),
    });

    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: pw::spa::param::ParamType::EnumFormat.as_raw(),
        properties,
    };

    PodSerializer::serialize(
        io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| {
        DesktopCaptureError::PipeWire(format!(
            "failed to serialize PipeWire video format pod: {e:?}"
        ))
    })
}

/// 构造 PipeWire `SPA_PARAM_EnumFormat` Pod 列表（严格按优先级：先 DMA-BUF 修饰符 Pod，再 SHM 兜底 Pod）：
/// - 对 `dmabuf_offers` 中每个有可用 modifier 的格式，生成携带 `SPA_FORMAT_VIDEO_modifier`
///   （flags = `MANDATORY | DONT_FIXATE`，值为 `SPA_CHOICE_Enum` 64-bit modifier 列表）的零拷贝协商 Pod；
/// - 末尾始终追加一个不含 `VideoModifier` 的标准 SHM 兜底 Pod。
pub fn build_pipewire_enum_format_pods(
    dmabuf_offers: &[PipeWireFormatOffer],
) -> Result<Vec<Vec<u8>>, DesktopCaptureError> {
    let mut pods = Vec::with_capacity(dmabuf_offers.len() + 1);

    for offer in dmabuf_offers {
        if offer.modifiers.is_empty() {
            continue;
        }
        let fmt_prop = pw::spa::pod::Property {
            key: pw::spa::param::format::FormatProperties::VideoFormat.as_raw(),
            flags: pw::spa::pod::PropertyFlags::empty(),
            value: pw::spa::pod::Value::Id(pw::spa::utils::Id(offer.format.as_raw())),
        };
        let alternatives: Vec<i64> = offer.modifiers.iter().map(|&m| m as i64).collect();
        let mod_prop = pw::spa::pod::Property {
            key: pw::spa::param::format::FormatProperties::VideoModifier.as_raw(),
            flags: pw::spa::pod::PropertyFlags::from_bits_retain(
                pw::spa::sys::SPA_POD_PROP_FLAG_MANDATORY
                    | pw::spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE,
            ),
            value: pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Long(
                pw::spa::utils::Choice(
                    pw::spa::utils::ChoiceFlags::empty(),
                    pw::spa::utils::ChoiceEnum::Enum {
                        default: alternatives[0],
                        alternatives,
                    },
                ),
            )),
        };
        pods.push(build_single_pipewire_format_pod(fmt_prop, Some(mod_prop))?);
    }

    // SHM 兜底格式 Pod（不携带 SPA_FORMAT_VIDEO_modifier）
    let shm_fmt_prop = pw::spa::pod::Property {
        key: pw::spa::param::format::FormatProperties::VideoFormat.as_raw(),
        flags: pw::spa::pod::PropertyFlags::empty(),
        value: pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Id(pw::spa::utils::Choice(
            pw::spa::utils::ChoiceFlags::empty(),
            pw::spa::utils::ChoiceEnum::Enum {
                default: pw::spa::utils::Id(VideoFormat::BGRx.as_raw()),
                alternatives: vec![
                    pw::spa::utils::Id(VideoFormat::BGRx.as_raw()),
                    pw::spa::utils::Id(VideoFormat::BGRA.as_raw()),
                    pw::spa::utils::Id(VideoFormat::RGBx.as_raw()),
                    pw::spa::utils::Id(VideoFormat::RGBA.as_raw()),
                ],
            },
        ))),
    };
    pods.push(build_single_pipewire_format_pod(shm_fmt_prop, None)?);
    Ok(pods)
}

fn build_pipewire_fixated_modifier_pod(
    format: VideoFormat,
    modifier: u64,
) -> Result<Vec<u8>, DesktopCaptureError> {
    let fmt_prop = pw::spa::pod::Property {
        key: pw::spa::param::format::FormatProperties::VideoFormat.as_raw(),
        flags: pw::spa::pod::PropertyFlags::empty(),
        value: pw::spa::pod::Value::Id(pw::spa::utils::Id(format.as_raw())),
    };
    let mod_prop = pw::spa::pod::Property {
        key: pw::spa::param::format::FormatProperties::VideoModifier.as_raw(),
        flags: pw::spa::pod::PropertyFlags::MANDATORY,
        value: pw::spa::pod::Value::Long(modifier as i64),
    };
    build_single_pipewire_format_pod(fmt_prop, Some(mod_prop))
}

/// 解析 PipeWire `param_changed(SPA_PARAM_Format)` 下发的格式 Pod，提取尺寸、像素格式、
/// 是否包含 `SPA_FORMAT_VIDEO_modifier` 以及协商出的真实 64-bit DRM modifier。
pub fn parse_pipewire_negotiated_format_pod(param: &Pod) -> Option<ParsedPipeWireVideoFormat> {
    let mut info = VideoInfoRaw::new();
    if info.parse(param).is_err() {
        return None;
    }
    let spa_format = info.format();
    let (vk_format, swap_rb) = map_spa_video_format_to_vk(spa_format)?;
    let size = info.size();

    let mut negotiated_modifier: Option<u64> = None;
    let mut needs_modifier_fixation = false;

    if let Ok((_, pw::spa::pod::Value::Object(obj))) =
        pw::spa::pod::deserialize::PodDeserializer::deserialize_any_from(param.as_bytes())
        && let Some(mod_prop) = obj
            .properties
            .iter()
            .find(|p| p.key == pw::spa::param::format::FormatProperties::VideoModifier.as_raw())
    {
        needs_modifier_fixation =
            (mod_prop.flags.bits() & pw::spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE) != 0;
        match &mod_prop.value {
            pw::spa::pod::Value::Long(m) => {
                negotiated_modifier = Some(*m as u64);
            }
            pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Long(choice)) => {
                let picked = match &choice.1 {
                    pw::spa::utils::ChoiceEnum::None(v) => Some(*v),
                    pw::spa::utils::ChoiceEnum::Enum {
                        default,
                        alternatives,
                    } => alternatives.first().copied().or(Some(*default)),
                    pw::spa::utils::ChoiceEnum::Range { default, .. } => Some(*default),
                    pw::spa::utils::ChoiceEnum::Step { default, .. } => Some(*default),
                    pw::spa::utils::ChoiceEnum::Flags { default, .. } => Some(*default),
                };
                negotiated_modifier = picked.map(|v| v as u64);
            }
            _ => {}
        }
    }

    Some(ParsedPipeWireVideoFormat {
        spa_format,
        width: size.width,
        height: size.height,
        vk_format,
        swap_rb,
        negotiated_modifier,
        needs_modifier_fixation,
    })
}

/// 按是否协商出 `SPA_FORMAT_VIDEO_modifier` 构造精确的 `SPA_PARAM_Buffers` `dataType` 参数 Pod：
/// - `use_dmabuf == true`：精确请求 `1 << SPA_DATA_DmaBuf`；
/// - `use_dmabuf == false`：请求 `(1 << SPA_DATA_MemFd) | (1 << SPA_DATA_MemPtr)`。
pub fn build_pipewire_buffers_param_pod(use_dmabuf: bool) -> Result<Vec<u8>, DesktopCaptureError> {
    let data_types_mask = if use_dmabuf {
        1i32 << DataType::DmaBuf.as_raw()
    } else {
        (1i32 << DataType::MemFd.as_raw()) | (1i32 << DataType::MemPtr.as_raw())
    };
    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: pw::spa::param::ParamType::Buffers.as_raw(),
        properties: vec![pw::spa::pod::Property {
            key: pw::spa::sys::SPA_PARAM_BUFFERS_dataType,
            flags: pw::spa::pod::PropertyFlags::empty(),
            value: pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Int(
                pw::spa::utils::Choice(
                    pw::spa::utils::ChoiceFlags::empty(),
                    pw::spa::utils::ChoiceEnum::Flags {
                        default: data_types_mask,
                        flags: vec![data_types_mask],
                    },
                ),
            )),
        }],
    };
    PodSerializer::serialize(
        io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| {
        DesktopCaptureError::PipeWire(format!(
            "failed to serialize PipeWire buffer param pod: {e:?}"
        ))
    })
}

/// Build a PipeWire `SPA_PARAM_Meta` Pod advertising support for `SPA_META_Cursor`.
pub fn build_pipewire_meta_cursor_param_pod() -> Result<Vec<u8>, DesktopCaptureError> {
    let min_size = (std::mem::size_of::<pw::spa::sys::spa_meta_cursor>()
        + std::mem::size_of::<pw::spa::sys::spa_meta_bitmap>()
        + 64 * 64 * 4) as i32;
    let max_size = (std::mem::size_of::<pw::spa::sys::spa_meta_cursor>()
        + std::mem::size_of::<pw::spa::sys::spa_meta_bitmap>()
        + 256 * 256 * 4) as i32;

    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: pw::spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            pw::spa::pod::Property {
                key: pw::spa::sys::SPA_PARAM_META_type,
                flags: pw::spa::pod::PropertyFlags::empty(),
                value: pw::spa::pod::Value::Id(pw::spa::utils::Id(pw::spa::sys::SPA_META_Cursor)),
            },
            pw::spa::pod::Property {
                key: pw::spa::sys::SPA_PARAM_META_size,
                flags: pw::spa::pod::PropertyFlags::empty(),
                value: pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Int(
                    pw::spa::utils::Choice(
                        pw::spa::utils::ChoiceFlags::empty(),
                        pw::spa::utils::ChoiceEnum::Range {
                            default: min_size,
                            min: min_size,
                            max: max_size,
                        },
                    ),
                )),
            },
        ],
    };
    PodSerializer::serialize(
        io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| {
        DesktopCaptureError::PipeWire(format!(
            "failed to serialize PipeWire MetaCursor param pod: {e:?}"
        ))
    })
}

fn map_spa_cursor_bitmap_format(fmt: VideoFormat) -> Option<CursorPixelFormat> {
    match fmt {
        VideoFormat::BGRA | VideoFormat::BGRx => Some(CursorPixelFormat::BgraPremul),
        VideoFormat::RGBA | VideoFormat::RGBx => Some(CursorPixelFormat::RgbaPremul),
        _ => None,
    }
}

fn is_pipewire_cursor_bitmap_fully_transparent(
    fmt: VideoFormat,
    width: u32,
    height: u32,
    stride_bytes: u32,
    data: &[u8],
) -> bool {
    if !matches!(fmt, VideoFormat::BGRA | VideoFormat::RGBA) {
        // BGRx / RGBx carry undefined X padding bytes and are always opaque.
        return false;
    }
    let row_bytes = (width as usize).saturating_mul(4);
    if row_bytes == 0 || height == 0 {
        return true;
    }
    let stride = (stride_bytes as usize).max(row_bytes);
    for row in 0..(height as usize) {
        let Some(start) = row.checked_mul(stride) else {
            break;
        };
        let end = start.saturating_add(row_bytes).min(data.len());
        if start >= end {
            break;
        }
        for px in data[start..end].as_chunks::<4>().0 {
            if px[3] != 0 {
                return false;
            }
        }
    }
    true
}

#[derive(Debug, Default)]
pub(crate) struct PipeWireCursorVisibilityTracker {
    visible: std::cell::Cell<Option<bool>>,
}

impl PipeWireCursorVisibilityTracker {
    pub(crate) fn process_meta_cursor(
        &self,
        cursor_meta: &pw::spa::buffer::meta::MetaCursor,
        output_size: Option<(u32, u32)>,
        observer: &CursorObserver,
    ) {
        // Per `<spa/buffer/meta.h>`: `spa_meta_cursor.id == 0` (`!is_valid()`) means
        // "there is no new cursor data" on this video frame — preserve prior visibility & position.
        if !cursor_meta.is_valid() {
            return;
        }
        let cursor_obs = decode_pipewire_meta_cursor(cursor_meta);
        let pos = output_size.and_then(|(width, height)| {
            if width > 0 && height > 0 {
                let p = cursor_meta.position();
                Some((p.x, p.y, width, height))
            } else {
                None
            }
        });
        self.process_frame(cursor_obs, pos, observer);
    }

    pub(crate) fn process_frame(
        &self,
        bitmap_obs: Option<CursorObservation>,
        position: Option<(i32, i32, u32, u32)>,
        observer: &CursorObserver,
    ) {
        match bitmap_obs {
            Some(CursorObservation::Hidden) => {
                if self.visible.get() != Some(false) {
                    self.visible.set(Some(false));
                    observer.notify(CursorObservation::Hidden);
                }
            }
            Some(CursorObservation::Bitmap(sample)) => {
                self.visible.set(Some(true));
                observer.notify(CursorObservation::Bitmap(sample));
            }
            Some(CursorObservation::Position { .. }) | None => {}
        }

        if self.visible.get() == Some(true)
            && let Some((x, y, output_width, output_height)) = position
            && output_width > 0
            && output_height > 0
        {
            observer.notify(CursorObservation::Position {
                x,
                y,
                output_width,
                output_height,
            });
        }
    }
}

fn decode_pipewire_meta_cursor(
    cursor: &pw::spa::buffer::meta::MetaCursor,
) -> Option<CursorObservation> {
    // `<spa/buffer/meta.h>`:
    // - `cursor.id == 0` (`!cursor.is_valid()`) -> no new cursor data on this frame (`None`);
    // - `cursor.bitmap_offset == 0` (`cursor.bitmap().is_none()`) -> no new bitmap info (`None`);
    // - `bitmap.format == 0` (`!bitmap.is_valid()`) -> no new bitmap info (`None`);
    // - `bitmap.offset == 0` (`< sizeof(spa_meta_bitmap)`) -> no image data / invisible (`Hidden`).
    if !cursor.is_valid() {
        return None;
    }
    let bitmap = cursor.bitmap()?;
    if !bitmap.is_valid() {
        return None;
    }
    if (bitmap.offset() as usize) < std::mem::size_of::<pw::spa::sys::spa_meta_bitmap>() {
        return Some(CursorObservation::Hidden);
    }
    let size = bitmap.size();
    if size.width == 0 || size.height == 0 {
        return Some(CursorObservation::Hidden);
    }
    let Some(data) = bitmap.bitmap_data() else {
        return Some(CursorObservation::Hidden);
    };
    if data.is_empty() {
        return Some(CursorObservation::Hidden);
    }
    let spa_fmt = bitmap.format();
    let pixel_fmt = map_spa_cursor_bitmap_format(spa_fmt)?;
    let stride = bitmap.stride().unsigned_abs();
    if is_pipewire_cursor_bitmap_fully_transparent(spa_fmt, size.width, size.height, stride, data) {
        return Some(CursorObservation::Hidden);
    }
    let hotspot = cursor.hotspot();
    Some(CursorObservation::Bitmap(CursorBitmapSample {
        width: size.width,
        height: size.height,
        stride,
        hotspot_x: hotspot.x,
        hotspot_y: hotspot.y,
        format: pixel_fmt,
        pixels: data.to_vec(),
    }))
}

fn dup_fd_cloexec(raw: RawFd) -> Option<OwnedFd> {
    if raw < 0 {
        return None;
    }
    let dup = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        None
    } else {
        Some(unsafe { OwnedFd::from_raw_fd(dup) })
    }
}

const MAX_PIPEWIRE_DMABUF_CACHE_SLOTS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PipeWireDmaBufCacheKey {
    st_dev: u64,
    st_ino: u64,
    width: u32,
    height: u32,
    vk_format_raw: i32,
    modifier: u64,
    stride: u32,
    offset: u32,
}

fn dmabuf_inode_id(fd: RawFd) -> Option<(u64, u64)> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &raw mut stat) };
    if rc == 0 && stat.st_ino != 0 {
        Some((stat.st_dev, stat.st_ino))
    } else {
        None
    }
}

/// Tier 3 PipeWire DMA-BUF 导入槽位缓存：按 Linux DMA-BUF 底层 inode + 尺寸/格式/修饰符缓存
/// `VkImage` / `VkDeviceMemory` / `VkImageView`，在格式世代变化或停止时统一释放，消除每帧重复导入销毁。
pub(crate) struct PipeWireDmaBufSlotCache {
    ctx: Arc<VulkanGpuContext>,
    current_epoch: u64,
    entries: HashMap<PipeWireDmaBufCacheKey, Arc<ImportedExternalVkImage>>,
    insertion_order: VecDeque<PipeWireDmaBufCacheKey>,
}

impl PipeWireDmaBufSlotCache {
    pub(crate) fn new(ctx: Arc<VulkanGpuContext>) -> Self {
        Self {
            ctx,
            current_epoch: 0,
            entries: HashMap::new(),
            insertion_order: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn clear(&mut self) {
        if !self.entries.is_empty() {
            self.ctx.wait_graphics_compute_idle();
            self.entries.clear();
            self.insertion_order.clear();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn get_or_import(
        &mut self,
        format_epoch: u64,
        fd: OwnedFd,
        width: u32,
        height: u32,
        vk_format: vk::Format,
        modifier: u64,
        stride: u32,
        offset: u32,
    ) -> Result<Arc<ImportedExternalVkImage>, DesktopCaptureError> {
        if format_epoch != self.current_epoch {
            self.clear();
            self.current_epoch = format_epoch;
        }
        let Some((st_dev, st_ino)) = dmabuf_inode_id(fd.as_raw_fd()) else {
            let imported = self
                .ctx
                .import_dmabuf_image(fd, width, height, vk_format, modifier, stride, offset)?;
            return Ok(Arc::new(imported));
        };
        let key = PipeWireDmaBufCacheKey {
            st_dev,
            st_ino,
            width,
            height,
            vk_format_raw: vk_format.as_raw(),
            modifier,
            stride,
            offset,
        };
        if let Some(cached) = self.entries.get(&key) {
            return Ok(Arc::clone(cached));
        }

        // 若单世代内槽位尺寸/格式发生变更（未触发 epoch 递增的异常情形），清空旧条目避免显存驻留。
        if let Some(existing_key) = self.insertion_order.front().copied()
            && (existing_key.width != width
                || existing_key.height != height
                || existing_key.vk_format_raw != vk_format.as_raw())
        {
            self.clear();
        }

        while self.entries.len() >= MAX_PIPEWIRE_DMABUF_CACHE_SLOTS {
            if let Some(oldest) = self.insertion_order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }

        let imported = Arc::new(
            self.ctx
                .import_dmabuf_image(fd, width, height, vk_format, modifier, stride, offset)?,
        );
        self.entries.insert(key, Arc::clone(&imported));
        self.insertion_order.push_back(key);
        Ok(imported)
    }
}

impl Drop for PipeWireDmaBufSlotCache {
    fn drop(&mut self) {
        self.clear();
    }
}

struct XdgPortalPipeWireBackend {
    portal_guard: Option<PortalSessionGuard>,
    quit_tx: pw::channel::Sender<()>,
    mailbox: Arc<LatestMailbox<PipeWireVideoSample>>,
    dmabuf_cache: PipeWireDmaBufSlotCache,
    worker: Option<JoinHandle<()>>,
}

impl XdgPortalPipeWireBackend {
    fn open(
        ctx: Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
    ) -> Result<Self, DesktopCaptureError> {
        let store = config
            .restore_token_path
            .as_ref()
            .map(RestoreTokenStore::new);
        let portal = open_portal_screencast_session(
            config.paint_cursors,
            config.cursor_observer.is_some(),
            store.as_ref(),
        )?;
        Self::start_pipewire_worker(
            ctx,
            portal.pw_fd,
            portal.node_id,
            Some(portal.guard),
            config.cursor_observer.clone(),
        )
    }

    /// Attach zero-copy PipeWire capture directly to an already-created XDG ScreenCast Portal
    /// `VIRTUAL` stream node (Portal session lifecycle remains owned by `VirtualDisplayManager`).
    fn open_existing_pipewire_node(
        ctx: Arc<VulkanGpuContext>,
        pw_fd: OwnedFd,
        node_id: u32,
        cursor_observer: Option<CursorObserver>,
    ) -> Result<Self, DesktopCaptureError> {
        Self::start_pipewire_worker(ctx, pw_fd, node_id, None, cursor_observer)
    }

    fn start_pipewire_worker(
        ctx: Arc<VulkanGpuContext>,
        pw_fd: OwnedFd,
        node_id: u32,
        portal_guard: Option<PortalSessionGuard>,
        cursor_observer: Option<CursorObserver>,
    ) -> Result<Self, DesktopCaptureError> {
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let mailbox = Arc::new(LatestMailbox::<PipeWireVideoSample>::new());
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        let mut dmabuf_offers = Vec::new();
        if ctx.supports_dma_buf_modifier() {
            for spa_fmt in [
                VideoFormat::BGRx,
                VideoFormat::BGRA,
                VideoFormat::RGBx,
                VideoFormat::RGBA,
            ] {
                if let Some((vk_fmt, _)) = map_spa_video_format_to_vk(spa_fmt) {
                    let modifiers = ctx.query_importable_dmabuf_modifiers(vk_fmt);
                    if !modifiers.is_empty() {
                        dmabuf_offers.push(PipeWireFormatOffer {
                            format: spa_fmt,
                            modifiers,
                        });
                    }
                }
            }
        }

        let mailbox_bg = Arc::clone(&mailbox);

        let worker = thread::Builder::new()
            .name("pico-pw-video".to_owned())
            .spawn(move || {
                run_pipewire_video_loop(
                    pw_fd,
                    node_id,
                    dmabuf_offers,
                    cursor_observer,
                    quit_rx,
                    mailbox_bg,
                    ready_tx,
                );
            })
            .map_err(|e| {
                DesktopCaptureError::PipeWire(format!("failed to spawn PipeWire thread: {e}"))
            })?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                portal_guard,
                quit_tx,
                mailbox,
                dmabuf_cache: PipeWireDmaBufSlotCache::new(ctx),
                worker: Some(worker),
            }),
            Ok(Err(msg)) => {
                let _ = quit_tx.send(());
                let _ = worker.join();
                drop(portal_guard);
                Err(DesktopCaptureError::PipeWire(msg))
            }
            Err(_) => {
                let _ = quit_tx.send(());
                let _ = worker.join();
                drop(portal_guard);
                Err(DesktopCaptureError::PipeWire(
                    "PipeWire video stream connection timed out".to_owned(),
                ))
            }
        }
    }

    fn capture_next_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<CapturedDesktopFrame>, DesktopCaptureError> {
        match self.mailbox.recv_timeout(timeout)? {
            Some(PipeWireVideoSample::DmaBuf {
                fd,
                format_epoch,
                width,
                height,
                vk_format,
                swap_rb,
                modifier,
                stride,
                offset,
                timestamp_ns,
            }) => {
                let imported = self.dmabuf_cache.get_or_import(
                    format_epoch,
                    fd,
                    width,
                    height,
                    vk_format,
                    modifier,
                    stride,
                    offset,
                )?;
                Ok(Some(CapturedDesktopFrame {
                    tier: DesktopCaptureTier::XdgPortalPipeWire,
                    width,
                    height,
                    timestamp_ns,
                    damage_rects: Vec::new(),
                    backing: CapturedFrameBacking::ImportedDmaBuf {
                        imported,
                        swap_rb,
                        flip_y: false,
                    },
                }))
            }
            Some(PipeWireVideoSample::CpuPixels {
                pixels,
                width,
                height,
                stride_bytes,
                vk_format,
                swap_rb,
                timestamp_ns,
            }) => Ok(Some(CapturedDesktopFrame {
                tier: DesktopCaptureTier::XdgPortalPipeWire,
                width,
                height,
                timestamp_ns,
                damage_rects: Vec::new(),
                backing: CapturedFrameBacking::CpuPixels {
                    pixels,
                    stride_bytes,
                    vk_format,
                    swap_rb,
                    flip_y: false,
                },
            })),
            None => Ok(None),
        }
    }
}

impl Drop for XdgPortalPipeWireBackend {
    fn drop(&mut self) {
        let _ = self.quit_tx.send(());
        self.mailbox.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.dmabuf_cache.clear();
        drop(self.portal_guard.take());
    }
}

fn run_pipewire_video_loop(
    pw_fd: OwnedFd,
    node_id: u32,
    dmabuf_offers: Vec<PipeWireFormatOffer>,
    cursor_observer: Option<CursorObserver>,
    quit_rx: pw::channel::Receiver<()>,
    mailbox: Arc<LatestMailbox<PipeWireVideoSample>>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    pw::init();
    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(m) => m,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("failed to create PipeWire MainLoop: {e:?}")));
            return;
        }
    };
    let context = match pw::context::ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("failed to create PipeWire Context: {e:?}")));
            return;
        }
    };
    let core = match context.connect_fd_rc(pw_fd, None) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(format!(
                "connect_fd_rc failed to connect Portal PipeWire: {e:?}"
            )));
            return;
        }
    };

    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
    };
    let stream = match pw::stream::StreamRc::new(core, "pico-desktop-capture", props) {
        Ok(s) => s,
        Err(e) => {
            let _ = ready_tx.send(Err(format!(
                "failed to create PipeWire video stream: {e:?}"
            )));
            return;
        }
    };

    #[derive(Clone, Copy)]
    struct NegotiatedPwFormat {
        width: u32,
        height: u32,
        vk_format: vk::Format,
        swap_rb: bool,
        modifier: Option<u64>,
    }
    let negotiated: Arc<Mutex<Option<NegotiatedPwFormat>>> = Arc::new(Mutex::new(None));
    let format_epoch = Arc::new(AtomicU64::new(1));
    let neg_param = Arc::clone(&negotiated);
    let neg_proc = Arc::clone(&negotiated);
    let epoch_param = Arc::clone(&format_epoch);
    let epoch_proc = Arc::clone(&format_epoch);
    let mailbox_proc = Arc::clone(&mailbox);
    let has_cursor_meta = cursor_observer.is_some();
    let cursor_observer_proc = cursor_observer;
    let cursor_tracker = PipeWireCursorVisibilityTracker::default();

    let _listener = match stream
        .add_local_listener::<()>()
        .param_changed(move |stream, _, id, param| {
            let Some(param) = param else {
                return;
            };
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Some(parsed) = parse_pipewire_negotiated_format_pod(param) else {
                return;
            };

            // PipeWire DMA-BUF 两阶段 fixation：若源端下发的格式带 DONT_FIXATE modifier 集合，
            // 先用已选定的单个 modifier 固定格式（同时附上 SHM 兜底），等待下一次最终确定后的回调。
            if parsed.needs_modifier_fixation
                && let Some(picked_modifier) = parsed.negotiated_modifier
            {
                if let (Ok(fixated_bytes), Ok(shm_pods)) = (
                    build_pipewire_fixated_modifier_pod(parsed.spa_format, picked_modifier),
                    build_pipewire_enum_format_pods(&[]),
                ) {
                    let mut raw_pods = vec![fixated_bytes];
                    raw_pods.extend(shm_pods);
                    let mut pod_refs: Vec<&Pod> =
                        raw_pods.iter().filter_map(|b| Pod::from_bytes(b)).collect();
                    if !pod_refs.is_empty() {
                        let _ = stream.update_params(&mut pod_refs);
                    }
                }
                return;
            }

            if let Ok(mut guard) = neg_param.lock() {
                *guard = Some(NegotiatedPwFormat {
                    width: parsed.width,
                    height: parsed.height,
                    vk_format: parsed.vk_format,
                    swap_rb: parsed.swap_rb,
                    modifier: parsed.negotiated_modifier,
                });
            }
            epoch_param.fetch_add(1, Ordering::AcqRel);
            let use_dmabuf = parsed.negotiated_modifier.is_some();
            if let Ok(buf_pod_bytes) = build_pipewire_buffers_param_pod(use_dmabuf) {
                let meta_cursor_bytes = if has_cursor_meta {
                    build_pipewire_meta_cursor_param_pod().ok()
                } else {
                    None
                };
                let mut params: Vec<&Pod> = Vec::with_capacity(2);
                if let Some(buf_pod) = Pod::from_bytes(&buf_pod_bytes) {
                    params.push(buf_pod);
                }
                if let Some(ref meta_bytes) = meta_cursor_bytes
                    && let Some(meta_pod) = Pod::from_bytes(meta_bytes)
                {
                    params.push(meta_pod);
                }
                if !params.is_empty() {
                    let _ = stream.update_params(&mut params);
                }
            }
        })
        .process(move |stream, _| {
            let Some(mut buf) = stream.dequeue_buffer() else {
                return;
            };
            let format_info = neg_proc.lock().ok().and_then(|g| *g);
            if let Some(observer) = cursor_observer_proc.as_ref()
                && let Some(cursor_meta) = buf.find_meta::<pw::spa::buffer::meta::MetaCursor>()
                && cursor_meta.is_valid()
            {
                let output_size = format_info.map(|f| (f.width, f.height));
                cursor_tracker.process_meta_cursor(cursor_meta, output_size, observer);
            }
            let Some(NegotiatedPwFormat {
                width,
                height,
                vk_format,
                swap_rb,
                modifier,
            }) = format_info
            else {
                return;
            };
            let cur_epoch = epoch_proc.load(Ordering::Acquire);
            let datas = buf.datas_mut();
            let Some(d0) = datas.first_mut() else {
                return;
            };
            let chunk = d0.chunk();
            let offset = chunk.offset();
            let size = chunk.size() as usize;
            let stride = if chunk.stride() > 0 {
                chunk.stride() as u32
            } else {
                width.saturating_mul(4)
            };
            let timestamp_ns = MonotonicNs::now();

            match d0.type_() {
                DataType::DmaBuf => {
                    if let Some(fd) = dup_fd_cloexec(d0.fd()) {
                        mailbox_proc.push_latest(PipeWireVideoSample::DmaBuf {
                            fd,
                            format_epoch: cur_epoch,
                            width,
                            height,
                            vk_format,
                            swap_rb,
                            modifier: modifier.unwrap_or(0),
                            stride,
                            offset,
                            timestamp_ns,
                        });
                    }
                }
                DataType::MemFd => {
                    let fd = d0.fd();
                    let map_len = (offset as usize).saturating_add(size);
                    if fd >= 0 && size > 0 {
                        let ptr = unsafe {
                            libc::mmap(
                                std::ptr::null_mut(),
                                map_len,
                                libc::PROT_READ,
                                libc::MAP_SHARED,
                                fd,
                                0,
                            )
                        };
                        if ptr != libc::MAP_FAILED {
                            let bytes = unsafe {
                                std::slice::from_raw_parts(
                                    ptr.cast::<u8>().add(offset as usize),
                                    size,
                                )
                            }
                            .to_vec();
                            unsafe {
                                libc::munmap(ptr, map_len);
                            }
                            mailbox_proc.push_latest(PipeWireVideoSample::CpuPixels {
                                pixels: bytes,
                                width,
                                height,
                                stride_bytes: stride,
                                vk_format,
                                swap_rb,
                                timestamp_ns,
                            });
                        }
                    }
                }
                DataType::MemPtr => {
                    if let Some(slice) = d0.data() {
                        let start = (offset as usize).min(slice.len());
                        let end = start.saturating_add(size).min(slice.len());
                        if end > start {
                            mailbox_proc.push_latest(PipeWireVideoSample::CpuPixels {
                                pixels: slice[start..end].to_vec(),
                                width,
                                height,
                                stride_bytes: stride,
                                vk_format,
                                swap_rb,
                                timestamp_ns,
                            });
                        }
                    }
                }
                _ => {}
            }
        })
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            let _ = ready_tx.send(Err(format!(
                "failed to register PipeWire video listener: {e:?}"
            )));
            return;
        }
    };

    let format_pods_bytes = match build_pipewire_enum_format_pods(&dmabuf_offers) {
        Ok(b) => b,
        Err(e) => {
            let _ = ready_tx.send(Err(e.to_string()));
            return;
        }
    };
    let mut params: Vec<&Pod> = format_pods_bytes
        .iter()
        .filter_map(|b| Pod::from_bytes(b))
        .collect();
    if params.is_empty() {
        let _ = ready_tx.send(Err(
            "failed to build PipeWire video format pod slice".to_owned()
        ));
        return;
    }

    if let Err(e) = stream.connect(
        Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        let _ = ready_tx.send(Err(format!(
            "failed to connect PipeWire video node {node_id}: {e:?}"
        )));
        return;
    }

    let ml_quit = mainloop.clone();
    let _quit_watch = quit_rx.attach(mainloop.loop_(), move |_| {
        ml_quit.quit();
    });

    let _ = ready_tx.send(Ok(()));
    mainloop.run();
    mailbox.close();
}

// =============================================================================
// 统一路线 2 三级自适应桌面采集源 `DesktopCaptureSource`
// =============================================================================

enum DesktopCaptureBackend {
    ExtImageCopy(Box<ExtImageCopyCaptureBackend>),
    WlrScreencopy(Box<WlrScreencopyBackend>),
    XdgPortalPipeWire(Box<XdgPortalPipeWireBackend>),
}

/// 路线 2 三级自适应桌面采集源（零合成器名称硬编码，动态探测协议能力自动选路）。
pub struct DesktopCaptureSource {
    tier: DesktopCaptureTier,
    backend: DesktopCaptureBackend,
}

impl DesktopCaptureSource {
    fn open_wayland_tiers_reusing_connection(
        ctx: &Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
        errors: &mut Vec<String>,
    ) -> Option<Self> {
        Self::open_wayland_tiers_with_connector(ctx, config, errors, || {
            Connection::connect_to_env()
                .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))
        })
    }

    fn open_wayland_tiers_with_connector<F>(
        ctx: &Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
        errors: &mut Vec<String>,
        connect_wayland: F,
    ) -> Option<Self>
    where
        F: Fn() -> Result<Connection, DesktopCaptureError>,
    {
        let conn = match connect_wayland() {
            Ok(c) => c,
            Err(msg) => {
                errors.push(format!("Tier1(ext-image-copy-capture-v1): {msg}"));
                errors.push(format!("Tier2(zwlr-screencopy-v1): {msg}"));
                return None;
            }
        };
        let caps = crate::capabilities::probe_wayland_globals_on_connection(&conn);
        let mut reusable_conn = Some(conn);
        if caps.wayland_image_copy_capture {
            let tier1_conn = reusable_conn.take().expect("initial Wayland connection");
            match ExtImageCopyCaptureBackend::open_with_connection(
                tier1_conn,
                Arc::clone(ctx),
                config,
            ) {
                Ok(b) => {
                    return Some(Self {
                        tier: DesktopCaptureTier::ExtImageCopyCapture,
                        backend: DesktopCaptureBackend::ExtImageCopy(Box::new(b)),
                    });
                }
                Err(err) => errors.push(format!("Tier1(ext-image-copy-capture-v1): {err}")),
            }
        } else {
            errors
                .push("Tier1(ext-image-copy-capture-v1): Wayland protocol unavailable".to_owned());
        }

        if caps.wayland_wlr_screencopy {
            let tier2_res = match reusable_conn.take() {
                Some(clean_conn) => {
                    WlrScreencopyBackend::open_with_connection(clean_conn, Arc::clone(ctx), config)
                }
                None => connect_wayland().and_then(|fresh| {
                    WlrScreencopyBackend::open_with_connection(fresh, Arc::clone(ctx), config)
                }),
            };
            match tier2_res {
                Ok(b) => {
                    return Some(Self {
                        tier: DesktopCaptureTier::WlrScreencopy,
                        backend: DesktopCaptureBackend::WlrScreencopy(Box::new(b)),
                    });
                }
                Err(err) => errors.push(format!("Tier2(zwlr-screencopy-v1): {err}")),
            }
        } else {
            errors.push("Tier2(zwlr-screencopy-v1): Wayland protocol unavailable".to_owned());
        }
        None
    }

    /// 按第一优先级 `ext-image-copy-capture-v1` → 第二优先级 `zwlr-screencopy-v1` →
    /// 第三优先级 `XDG Desktop Portal ScreenCast + PipeWire` 顺序自动动态选路。
    pub fn open_auto(
        ctx: Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
    ) -> Result<Self, DesktopCaptureError> {
        let mut errors = Vec::new();
        if let Some(wayland_src) =
            Self::open_wayland_tiers_reusing_connection(&ctx, config, &mut errors)
        {
            return Ok(wayland_src);
        }

        match XdgPortalPipeWireBackend::open(ctx, config) {
            Ok(b) => Ok(Self {
                tier: DesktopCaptureTier::XdgPortalPipeWire,
                backend: DesktopCaptureBackend::XdgPortalPipeWire(Box::new(b)),
            }),
            Err(err) => {
                errors.push(format!("Tier3(xdg-portal+pipewire): {err}"));
                Err(DesktopCaptureError::AllTiersUnavailable(errors.join("; ")))
            }
        }
    }

    /// Open a native Wayland output (such as a compositor headless virtual output) strictly via
    /// Tier 1 (`ext-image-copy-capture-v1`) or Tier 2 (`zwlr-screencopy-v1`) without falling back
    /// to an interactive XDG Portal monitor dialog.
    pub fn open_wayland_output(
        ctx: Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
    ) -> Result<Self, DesktopCaptureError> {
        let mut strict_cfg = config.clone();
        if strict_cfg.connector_name.is_some() {
            strict_cfg.strict_connector_match = true;
        }
        let mut errors = Vec::new();
        if let Some(wayland_src) =
            Self::open_wayland_tiers_reusing_connection(&ctx, &strict_cfg, &mut errors)
        {
            return Ok(wayland_src);
        }
        Err(DesktopCaptureError::AllTiersUnavailable(errors.join("; ")))
    }

    /// Attach zero-copy PipeWire capture directly to a live PipeWire video node (e.g. an XDG
    /// ScreenCast Portal `VIRTUAL` output managed by `VirtualDisplayManager`).
    pub fn open_pipewire_node(
        ctx: Arc<VulkanGpuContext>,
        pw_fd: OwnedFd,
        node_id: u32,
        cursor_observer: Option<CursorObserver>,
    ) -> Result<Self, DesktopCaptureError> {
        let backend = XdgPortalPipeWireBackend::open_existing_pipewire_node(
            ctx,
            pw_fd,
            node_id,
            cursor_observer,
        )?;
        Ok(Self {
            tier: DesktopCaptureTier::XdgPortalPipeWire,
            backend: DesktopCaptureBackend::XdgPortalPipeWire(Box::new(backend)),
        })
    }

    /// 显式打开指定层级的采集后端（用于分层测试与调试）。
    pub fn open_tier(
        ctx: Arc<VulkanGpuContext>,
        tier: DesktopCaptureTier,
        config: &DesktopCaptureConfig,
    ) -> Result<Self, DesktopCaptureError> {
        let backend = match tier {
            DesktopCaptureTier::ExtImageCopyCapture => DesktopCaptureBackend::ExtImageCopy(
                Box::new(ExtImageCopyCaptureBackend::open(ctx, config)?),
            ),
            DesktopCaptureTier::WlrScreencopy => DesktopCaptureBackend::WlrScreencopy(Box::new(
                WlrScreencopyBackend::open(ctx, config)?,
            )),
            DesktopCaptureTier::XdgPortalPipeWire => DesktopCaptureBackend::XdgPortalPipeWire(
                Box::new(XdgPortalPipeWireBackend::open(ctx, config)?),
            ),
        };
        Ok(Self { tier, backend })
    }

    pub const fn tier(&self) -> DesktopCaptureTier {
        self.tier
    }

    /// Live-toggle whether the desktop video stream paints the embedded compositor cursor
    /// (`false` during PCH unified 3D cursor mode to eliminate ghosting, `true` in local desktop mode).
    pub fn set_paint_cursors(&mut self, paint_cursors: bool) {
        match &mut self.backend {
            DesktopCaptureBackend::ExtImageCopy(b) => b.set_paint_cursors(paint_cursors),
            DesktopCaptureBackend::WlrScreencopy(b) => b.paint_cursors = paint_cursors,
            DesktopCaptureBackend::XdgPortalPipeWire(_) => {
                // Portal ScreenCast cursor mode is negotiated at session creation; avoid re-prompting.
            }
        }
    }

    /// 捕获下一帧桌面画面（超时无画面更新时返回 `Ok(None)`，不无限阻塞）。
    pub fn capture_next_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<CapturedDesktopFrame>, DesktopCaptureError> {
        match &mut self.backend {
            DesktopCaptureBackend::ExtImageCopy(b) => b.capture_next_frame(timeout),
            DesktopCaptureBackend::WlrScreencopy(b) => b.capture_next_frame(timeout),
            DesktopCaptureBackend::XdgPortalPipeWire(b) => b.capture_next_frame(timeout),
        }
    }
}

// =============================================================================
// 物理屏无损串流切分辨率管线：`DesktopStreamPipeline`
// =============================================================================

#[derive(Debug, thiserror::Error)]
pub enum DesktopStreamError {
    #[error("desktop capture error: {0}")]
    Capture(#[from] DesktopCaptureError),

    #[error("GPU preprocess error: {0}")]
    Preprocess(#[from] PreprocessError),

    #[error("video encoder error: {0}")]
    Encode(#[from] VideoEncoderError),
}

/// 桌面采集 → GPU 预处理缩放/转码 → 硬件编码一体化管线。
///
/// 物理屏收到 `SetDisplayResolutionRequest` 时，仅调用 [`Self::reconfigure_stream_resolution`]
/// 热更新预处理输出分辨率与编码器分辨率，绝对不触碰宿主机物理显示模式。
pub struct DesktopStreamPipeline {
    capture: DesktopCaptureSource,
    preprocess: FramePreprocessPass,
    encoder: Box<dyn VideoEncoderBackend>,
}

impl DesktopStreamPipeline {
    pub fn new(
        capture: DesktopCaptureSource,
        preprocess: FramePreprocessPass,
        encoder: Box<dyn VideoEncoderBackend>,
    ) -> Self {
        Self {
            capture,
            preprocess,
            encoder,
        }
    }

    pub const fn capture_tier(&self) -> DesktopCaptureTier {
        self.capture.tier()
    }

    pub fn stream_resolution(&self) -> (u32, u32) {
        let cfg = self.encoder.config();
        (cfg.width, cfg.height)
    }

    /// 无损串流切分辨率：仅热更新 GPU 预处理缩放目标与硬件编码器输出分辨率，绝不修改物理显示器模式。
    pub fn reconfigure_stream_resolution(
        &mut self,
        target_width: u32,
        target_height: u32,
    ) -> Result<(), DesktopStreamError> {
        let fps = self.encoder.config().fps;
        let fmt = self.encoder.config().codec.required_input_format();
        self.preprocess
            .reconfigure(target_width, target_height, fmt)?;
        self.encoder.reconfigure(target_width, target_height, fps)?;
        Ok(())
    }

    pub fn request_idr(&mut self) {
        self.encoder.request_idr();
    }

    pub fn update_bitrate(&mut self, bitrate_bps: u64) -> Result<(), DesktopStreamError> {
        self.encoder.update_bitrate(bitrate_bps)?;
        Ok(())
    }

    /// 捕获一帧桌面画面并经 `FramePreprocessPass` + `VideoEncoderBackend` 零拷贝缩放硬编。
    ///
    /// - 预处理 GPU 读取源图像完成后立刻通过回调归还抓屏缓冲槽位为 `Free`；
    /// - 若超时未产生新画面则返回 `Ok(None)`。
    pub fn capture_and_encode_next(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(CapturedDesktopFrameMeta, EncodedVideoPacket)>, DesktopStreamError> {
        let Some(frame) = self.capture.capture_next_frame(timeout)? else {
            return Ok(None);
        };
        let meta = CapturedDesktopFrameMeta {
            tier: frame.tier,
            source_width: frame.width,
            source_height: frame.height,
            timestamp_ns: frame.timestamp_ns,
            damage_rects: frame.damage_rects.clone(),
            zero_copy: frame.is_zero_copy(),
        };
        let packet = self.encode_captured_frame(frame)?;
        Ok(Some((meta, packet)))
    }

    /// 将单帧 `CapturedDesktopFrame` 经 GPU 信号量直连预处理与硬件视频编码器，编码完成立刻归还上游槽位。
    pub fn encode_captured_frame(
        &mut self,
        frame: CapturedDesktopFrame,
    ) -> Result<EncodedVideoPacket, DesktopStreamError> {
        let pts_ns = frame.timestamp_ns.as_ns();
        let copy_target = self.encoder.prepare_input_target();
        let mut _uploaded_keepalive = None;

        let mut pending = match &frame.backing {
            CapturedFrameBacking::PooledDmaBuf {
                image,
                image_view,
                vk_format,
                swap_rb,
                flip_y,
                ..
            } => {
                let input = PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: *image,
                        cached_view: *image_view,
                        format: *vk_format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::GENERAL,
                    },
                    swap_rb: *swap_rb,
                    flip_y: *flip_y,
                };
                self.preprocess
                    .submit_frame_async(&input, None, None, Some(copy_target))?
            }
            CapturedFrameBacking::ImportedDmaBuf {
                imported,
                swap_rb,
                flip_y,
            } => {
                let input = PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: imported.image,
                        cached_view: Some(imported.view),
                        format: imported.vk_format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::GENERAL,
                    },
                    swap_rb: *swap_rb,
                    flip_y: *flip_y,
                };
                self.preprocess
                    .submit_frame_async(&input, None, None, Some(copy_target))?
            }
            CapturedFrameBacking::CpuPixels {
                pixels,
                stride_bytes,
                vk_format,
                swap_rb,
                flip_y,
            } => {
                let uploaded = self.preprocess.upload_cpu_pixels(
                    pixels,
                    frame.width,
                    frame.height,
                    *stride_bytes,
                    *vk_format,
                )?;
                let input = PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: uploaded.image,
                        cached_view: Some(uploaded.view),
                        format: uploaded.format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    },
                    swap_rb: *swap_rb,
                    flip_y: *flip_y,
                };
                let p =
                    self.preprocess
                        .submit_frame_async(&input, None, None, Some(copy_target))?;
                _uploaded_keepalive = Some(uploaded);
                p
            }
        };

        let pkt_res = self.encoder.encode_prepared_frame(pts_ns);
        if pkt_res.is_ok() {
            pending.mark_gpu_completed();
        }
        drop(pending);
        drop(_uploaded_keepalive);
        drop(frame);
        Ok(pkt_res?)
    }

    pub fn encoder_mut(&mut self) -> &mut dyn VideoEncoderBackend {
        self.encoder.as_mut()
    }
}

/// 采集帧元数据摘要（供诊断与端到端测试断言）。
#[derive(Clone, Debug)]
pub struct CapturedDesktopFrameMeta {
    pub tier: DesktopCaptureTier,
    pub source_width: u32,
    pub source_height: u32,
    pub timestamp_ns: MonotonicNs,
    pub damage_rects: Vec<DamageRect>,
    pub zero_copy: bool,
}

/// 验证当前环境在 `wayland-client` 上是否存在 `ext-image-copy-capture-v1` / `zwlr-screencopy-v1` 协议。
pub fn probe_wayland_capture_tiers_from_env() -> Vec<DesktopCaptureTier> {
    let mut tiers = Vec::new();
    let Ok(conn) = Connection::connect_to_env() else {
        return tiers;
    };
    let probed = crate::capabilities::probe_wayland_globals_on_connection(&conn);
    if probed.wayland_image_copy_capture {
        tiers.push(DesktopCaptureTier::ExtImageCopyCapture);
    }
    if probed.wayland_wlr_screencopy {
        tiers.push(DesktopCaptureTier::WlrScreencopy);
    }
    tiers
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    struct DropTrackFrame {
        id: u32,
        released: Arc<AtomicUsize>,
    }

    impl Drop for DropTrackFrame {
        fn drop(&mut self) {
            self.released.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn latest_mailbox_evicts_unconsumed_frame_and_releases_slot_immediately() {
        let mailbox = LatestMailbox::<DropTrackFrame>::new();
        let released = Arc::new(AtomicUsize::new(0));

        mailbox.push_latest(DropTrackFrame {
            id: 1,
            released: Arc::clone(&released),
        });
        assert_eq!(released.load(Ordering::Acquire), 0);

        // 在消费者取走第 1 帧之前投递第 2 帧：必须立即淘汰并释放第 1 帧，仅保留最新帧。
        mailbox.push_latest(DropTrackFrame {
            id: 2,
            released: Arc::clone(&released),
        });
        assert_eq!(
            released.load(Ordering::Acquire),
            1,
            "旧帧未被消费时必须被立即淘汰并归还槽位"
        );

        let latest = mailbox
            .recv_timeout(Duration::from_millis(50))
            .expect("recv_timeout 不应失败")
            .expect("应立即读到最新帧");
        assert_eq!(latest.id, 2);
        drop(latest);
        assert_eq!(released.load(Ordering::Acquire), 2);
    }

    #[test]
    fn dispatch_wayland_with_timeout_returns_immediately_when_done_after_pending() {
        let (client_sock, _server_sock) =
            UnixStream::pair().expect("UnixStream::pair 应成功创建隔离套接字");
        let conn = Connection::from_socket(client_sock).expect("Connection::from_socket 应成功");
        let mut queue: EventQueue<bool> = conn.new_event_queue();
        let mut done = true;

        let started = Instant::now();
        let deadline = started + Duration::from_secs(5);
        let ready = dispatch_wayland_with_timeout(&conn, &mut queue, &mut done, deadline, |s| *s)
            .expect("dispatch_wayland_with_timeout 不应报错");
        assert!(
            ready,
            "首轮 dispatch_pending 后条件已满足时必须直接返回 true"
        );
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "条件已满足时绝不应继续阻塞 poll（耗时 {:?}）",
            started.elapsed()
        );
    }

    #[test]
    fn pipewire_dmabuf_slot_cache_reuses_imported_image_and_invalidates_on_epoch_change() {
        let Ok(ctx) = VulkanGpuContext::new_default() else {
            return;
        };
        if !ctx.supports_dma_buf_modifier() {
            return;
        }
        let modifiers = ctx.query_importable_dmabuf_modifiers(vk::Format::B8G8R8A8_UNORM);
        if modifiers.is_empty() {
            return;
        }
        let Ok(exported) =
            ctx.allocate_exportable_dmabuf_image(256, 256, vk::Format::B8G8R8A8_UNORM, &modifiers)
        else {
            return;
        };

        let mut cache = PipeWireDmaBufSlotCache::new(Arc::clone(&ctx));
        assert_eq!(cache.len(), 0);

        let fd1 = exported.dup_dmabuf_fd().expect("dup_dmabuf_fd #1 应成功");
        let imp1 = cache
            .get_or_import(
                1,
                fd1,
                exported.width,
                exported.height,
                exported.vk_format,
                exported.modifier,
                exported.row_pitch,
                exported.offset,
            )
            .expect("首次导入 DMA-BUF 应成功");
        assert_eq!(cache.len(), 1);

        let fd2 = exported.dup_dmabuf_fd().expect("dup_dmabuf_fd #2 应成功");
        let imp2 = cache
            .get_or_import(
                1,
                fd2,
                exported.width,
                exported.height,
                exported.vk_format,
                exported.modifier,
                exported.row_pitch,
                exported.offset,
            )
            .expect("同世代同槽位再次导入应命中缓存");
        assert_eq!(cache.len(), 1);
        assert!(
            Arc::ptr_eq(&imp1, &imp2),
            "同槽位 DMA-BUF 必须复用已缓存的 ImportedExternalVkImage（含 VkImage / VkImageView）"
        );
        assert_eq!(imp1.image, imp2.image);
        assert_eq!(imp1.view, imp2.view);

        // 格式世代变更后必须释放旧槽位缓存并重新导入。
        let fd3 = exported.dup_dmabuf_fd().expect("dup_dmabuf_fd #3 应成功");
        let imp3 = cache
            .get_or_import(
                2,
                fd3,
                exported.width,
                exported.height,
                exported.vk_format,
                exported.modifier,
                exported.row_pitch,
                exported.offset,
            )
            .expect("世代变更后重新导入应成功");
        assert_eq!(cache.len(), 1);
        assert!(
            !Arc::ptr_eq(&imp1, &imp3),
            "format_epoch 变更后必须失效旧缓存并重建导入对象"
        );

        drop(imp1);
        drop(imp2);
        drop(imp3);
        cache.clear();
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn pipewire_transparent_placeholder_cursor_emits_hidden_without_zero_zero_position() {
        // 1) niri `add_invisible_cursor` writes 1x1 BGRA [0, 0, 0, 0] -> fully transparent!
        assert!(is_pipewire_cursor_bitmap_fully_transparent(
            VideoFormat::BGRA,
            1,
            1,
            4,
            &[0, 0, 0, 0]
        ));
        // Padded rows with all-zero alpha in active columns -> fully transparent.
        assert!(is_pipewire_cursor_bitmap_fully_transparent(
            VideoFormat::RGBA,
            2,
            2,
            16,
            &[
                10, 20, 30, 0, 40, 50, 60, 0, 255, 255, 255, 255, 0, 0, 0,
                0, // row 0 (padded)
                1, 2, 3, 0, 4, 5, 6, 0, 255, 255, 255, 255, 0, 0, 0, 0, // row 1 (padded)
            ]
        ));
        // Non-zero alpha pixel -> visible!
        assert!(!is_pipewire_cursor_bitmap_fully_transparent(
            VideoFormat::BGRA,
            1,
            1,
            4,
            &[0, 0, 0, 1]
        ));
        // BGRx / RGBx have undefined X padding bytes and must NEVER be misclassified as invisible.
        assert!(!is_pipewire_cursor_bitmap_fully_transparent(
            VideoFormat::BGRx,
            1,
            1,
            4,
            &[255, 255, 255, 0]
        ));

        // 2) Full PipeWireCursorVisibilityTracker lifecycle + SharedCursorPosition + EdgePushDetector
        let recorded = Arc::new(Mutex::new(Vec::<CursorObservation>::new()));
        let cursor_pos = crate::host_input_capture::SharedCursorPosition::new();
        let rec_clone = Arc::clone(&recorded);
        let pos_clone = cursor_pos.clone();
        let observer = CursorObserver::new(move |obs| {
            match &obs {
                CursorObservation::Position {
                    x,
                    y,
                    output_width,
                    output_height,
                } => {
                    pos_clone.update(crate::host_input_capture::HostCursorPosition {
                        display_id: "100".to_owned(),
                        x: *x,
                        y: *y,
                        output_width: *output_width,
                        output_height: *output_height,
                    });
                }
                CursorObservation::Hidden => {
                    pos_clone.clear_display("100");
                }
                CursorObservation::Bitmap(_) => {}
            }
            rec_clone.lock().unwrap().push(obs);
        });

        let tracker = PipeWireCursorVisibilityTracker::default();

        // Frame 1: invisible 1x1 transparent placeholder at (0, 0) -> emits Hidden once, NO Position(0, 0)!
        tracker.process_frame(
            Some(CursorObservation::Hidden),
            Some((0, 0, 1920, 1080)),
            &observer,
        );
        // Frame 2: repeated invisible placeholder at (0, 0) -> deduplicated, still NO Position(0, 0)!
        tracker.process_frame(
            Some(CursorObservation::Hidden),
            Some((0, 0, 1920, 1080)),
            &observer,
        );
        assert!(cursor_pos.snapshot().is_none());
        assert_eq!(recorded.lock().unwrap().len(), 1);
        assert!(matches!(
            recorded.lock().unwrap()[0],
            CursorObservation::Hidden
        ));

        // Moving mouse left/up >= 48px while cursor is hidden MUST NOT trigger edge push!
        let mut edge_detector = crate::host_input_capture::EdgePushDetector::default();
        assert!(
            edge_detector
                .on_relative_motion(
                    -60,
                    -60,
                    cursor_pos.snapshot().as_ref(),
                    false,
                    Instant::now()
                )
                .is_none()
        );

        // Frame 3: real visible cursor bitmap arrives at center (960, 540) -> Bitmap + Position(960, 540).
        recorded.lock().unwrap().clear();
        tracker.process_frame(
            Some(CursorObservation::Bitmap(CursorBitmapSample {
                width: 1,
                height: 1,
                stride: 4,
                hotspot_x: 0,
                hotspot_y: 0,
                format: CursorPixelFormat::BgraPremul,
                pixels: vec![255, 255, 255, 255],
            })),
            Some((960, 540, 1920, 1080)),
            &observer,
        );
        assert_eq!(recorded.lock().unwrap().len(), 2);
        assert_eq!(cursor_pos.snapshot().map(|p| (p.x, p.y)), Some((960, 540)));

        // Frame 4: cursor moves without bitmap redraw (`bitmap_obs = None`) -> Position updated to (400, 300).
        recorded.lock().unwrap().clear();
        tracker.process_frame(None, Some((400, 300, 1920, 1080)), &observer);
        assert_eq!(cursor_pos.snapshot().map(|p| (p.x, p.y)), Some((400, 300)));

        // Frame 5: cursor hides / leaves monitor -> niri sends 1x1 transparent placeholder at (0, 0):
        // must clear display position and NEVER overwrite with (0, 0)!
        recorded.lock().unwrap().clear();
        tracker.process_frame(
            Some(CursorObservation::Hidden),
            Some((0, 0, 1920, 1080)),
            &observer,
        );
        assert!(cursor_pos.snapshot().is_none());
        assert_eq!(recorded.lock().unwrap().len(), 1);
        assert!(matches!(
            recorded.lock().unwrap()[0],
            CursorObservation::Hidden
        ));
        assert!(
            edge_detector
                .on_relative_motion(
                    -80,
                    0,
                    cursor_pos.snapshot().as_ref(),
                    false,
                    Instant::now()
                )
                .is_none()
        );
    }

    #[test]
    fn pipewire_meta_cursor_spa_semantics_preserves_idle_frame_position_and_detects_zero_offset_hidden()
     {
        #[repr(C, align(8))]
        struct RawCursorMetaArena {
            bytes: [u8; 256],
        }

        fn build_raw_meta_cursor<'a>(
            arena: &'a mut RawCursorMetaArena,
            id: u32,
            pos_x: i32,
            pos_y: i32,
            bitmap_spec: Option<(u32, u32, u32, u32, &[u8])>,
        ) -> &'a pw::spa::buffer::meta::MetaCursor {
            arena.bytes.fill(0);
            let cursor_sz = std::mem::size_of::<pw::spa::sys::spa_meta_cursor>();
            let bitmap_sz = std::mem::size_of::<pw::spa::sys::spa_meta_bitmap>();
            // SAFETY: `arena` is 8-byte aligned and 256 bytes > `spa_meta_cursor + spa_meta_bitmap + pixels`.
            unsafe {
                let c_ptr = arena
                    .bytes
                    .as_mut_ptr()
                    .cast::<pw::spa::sys::spa_meta_cursor>();
                (*c_ptr).id = id;
                (*c_ptr).position.x = pos_x;
                (*c_ptr).position.y = pos_y;
                if let Some((fmt, w, h, data_off, pixels)) = bitmap_spec {
                    (*c_ptr).bitmap_offset = cursor_sz as u32;
                    let b_ptr = arena
                        .bytes
                        .as_mut_ptr()
                        .add(cursor_sz)
                        .cast::<pw::spa::sys::spa_meta_bitmap>();
                    (*b_ptr).format = fmt;
                    (*b_ptr).size.width = w;
                    (*b_ptr).size.height = h;
                    (*b_ptr).stride = (w.saturating_mul(4)) as i32;
                    (*b_ptr).offset = data_off;
                    if (data_off as usize) >= bitmap_sz && !pixels.is_empty() {
                        let dst = arena.bytes.as_mut_ptr().add(cursor_sz + data_off as usize);
                        std::ptr::copy_nonoverlapping(pixels.as_ptr(), dst, pixels.len());
                    }
                } else {
                    (*c_ptr).bitmap_offset = 0;
                }
                &*(c_ptr.cast::<pw::spa::buffer::meta::MetaCursor>())
            }
        }

        let bitmap_sz = std::mem::size_of::<pw::spa::sys::spa_meta_bitmap>() as u32;
        let bgra_raw = VideoFormat::BGRA.as_raw();
        let mut arena = RawCursorMetaArena { bytes: [0; 256] };

        let recorded = Arc::new(Mutex::new(Vec::<CursorObservation>::new()));
        let cursor_pos = crate::host_input_capture::SharedCursorPosition::new();
        let rec_clone = Arc::clone(&recorded);
        let pos_clone = cursor_pos.clone();
        let observer = CursorObserver::new(move |obs| {
            match &obs {
                CursorObservation::Position {
                    x,
                    y,
                    output_width,
                    output_height,
                } => {
                    pos_clone.update(crate::host_input_capture::HostCursorPosition {
                        display_id: "100".to_owned(),
                        x: *x,
                        y: *y,
                        output_width: *output_width,
                        output_height: *output_height,
                    });
                }
                CursorObservation::Hidden => {
                    pos_clone.clear_display("100");
                }
                CursorObservation::Bitmap(_) => {}
            }
            rec_clone.lock().unwrap().push(obs);
        });
        let tracker = PipeWireCursorVisibilityTracker::default();

        // 1) Initial visible cursor frame (`id = 1`, opaque 1x1 BGRA) at (960, 540):
        let m1 = build_raw_meta_cursor(
            &mut arena,
            1,
            960,
            540,
            Some((bgra_raw, 1, 1, bitmap_sz, &[255, 255, 255, 255])),
        );
        tracker.process_meta_cursor(m1, Some((1920, 1080)), &observer);
        assert_eq!(cursor_pos.snapshot().map(|p| (p.x, p.y)), Some((960, 540)));

        // 2) GNOME/KDE idle video-only refresh frame (`id = 0` -> `!cursor.is_valid()`):
        //    "there is no new cursor data" -> MUST NOT emit `Hidden` or clear `(960, 540)`!
        recorded.lock().unwrap().clear();
        let m_idle = build_raw_meta_cursor(&mut arena, 0, 0, 0, None);
        assert!(decode_pipewire_meta_cursor(m_idle).is_none());
        tracker.process_meta_cursor(m_idle, Some((1920, 1080)), &observer);
        assert!(
            recorded.lock().unwrap().is_empty(),
            "id == 0 idle frame must emit zero cursor observations"
        );
        assert_eq!(
            cursor_pos.snapshot().map(|p| (p.x, p.y)),
            Some((960, 540)),
            "id == 0 idle frame must preserve existing visible cursor position"
        );

        // 3) Frame with `bitmap.format == 0` (`!bitmap.is_valid()`, "no new bitmap information")
        //    moving cursor to `(300, 540)` -> MUST return `None` for bitmap_obs and update Position!
        let m_fmt0 = build_raw_meta_cursor(&mut arena, 1, 300, 540, Some((0, 0, 0, 0, &[])));
        assert!(decode_pipewire_meta_cursor(m_fmt0).is_none());
        tracker.process_meta_cursor(m_fmt0, Some((1920, 1080)), &observer);
        assert_eq!(cursor_pos.snapshot().map(|p| (p.x, p.y)), Some((300, 540)));

        // 4) Subsequent pure-motion frame (`id = 1, bitmap_offset = 0`) moving to outer left edge `(0, 540)`:
        //    must update position and allow outer-edge sustained push >= 48px to trigger!
        let m_move_edge = build_raw_meta_cursor(&mut arena, 1, 0, 540, None);
        assert!(decode_pipewire_meta_cursor(m_move_edge).is_none());
        tracker.process_meta_cursor(m_move_edge, Some((1920, 1080)), &observer);
        assert_eq!(cursor_pos.snapshot().map(|p| (p.x, p.y)), Some((0, 540)));
        let mut edge_detector = crate::host_input_capture::EdgePushDetector::default();
        assert!(
            edge_detector
                .on_relative_motion(
                    -60,
                    0,
                    cursor_pos.snapshot().as_ref(),
                    false,
                    Instant::now()
                )
                .is_some(),
            "outer-edge push after an id == 0 idle frame must still trigger PCH entry"
        );

        // 5) SPA standard invisible cursor (`id = 1, format = BGRA, bitmap.offset = 0`):
        //    `<spa/buffer/meta.h>:120` "An offset of 0 means no image data (invisible)" -> MUST emit Hidden!
        recorded.lock().unwrap().clear();
        let m_off0_hidden =
            build_raw_meta_cursor(&mut arena, 1, 0, 0, Some((bgra_raw, 16, 16, 0, &[])));
        assert!(matches!(
            decode_pipewire_meta_cursor(m_off0_hidden),
            Some(CursorObservation::Hidden)
        ));
        tracker.process_meta_cursor(m_off0_hidden, Some((1920, 1080)), &observer);
        assert!(
            cursor_pos.snapshot().is_none(),
            "bitmap.offset == 0 must clear display cursor position"
        );
        assert_eq!(recorded.lock().unwrap().len(), 1);
        assert!(matches!(
            recorded.lock().unwrap()[0],
            CursorObservation::Hidden
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn portal_screencast_keeps_creating_dbus_connection_alive_and_closes_on_same_sender() {
        use std::process::{Child, Command, Stdio};

        struct LocalDbusDaemon {
            child: Child,
            address: String,
        }
        impl LocalDbusDaemon {
            fn start(dir: &std::path::Path) -> Option<Self> {
                let sock_path = dir.join("portal_sc_bus.sock");
                let addr = format!("unix:path={}", sock_path.display());
                let cfg_path = dir.join("dbus.conf");
                let conf = format!(
                    r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{addr}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
    <allow send_type="method_call"/>
    <allow send_type="signal"/>
    <allow send_type="method_return"/>
    <allow send_type="error"/>
  </policy>
</busconfig>
"#
                );
                std::fs::write(&cfg_path, conf).ok()?;
                let child = Command::new("dbus-daemon")
                    .arg(format!("--config-file={}", cfg_path.display()))
                    .arg("--nofork")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .ok()?;
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    if sock_path.exists() {
                        return Some(Self {
                            child,
                            address: addr,
                        });
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                None
            }
        }
        impl Drop for LocalDbusDaemon {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        #[derive(Default)]
        struct PortalTrace {
            creator_senders: Vec<String>,
            close_senders: Vec<(String, String, bool)>,
            fail_next_start: bool,
            seq: u32,
        }

        struct SameSenderSession {
            path: String,
            trace: Arc<Mutex<PortalTrace>>,
        }

        #[zbus::interface(name = "org.freedesktop.portal.Session")]
        impl SameSenderSession {
            async fn close(
                &self,
                #[zbus(header)] hdr: zbus::message::Header<'_>,
            ) -> zbus::fdo::Result<()> {
                let caller = hdr
                    .sender()
                    .map(|s| s.as_str().to_owned())
                    .unwrap_or_default();
                let mut tr = self.trace.lock().unwrap();
                let expected = tr.creator_senders.last().cloned().unwrap_or_default();
                let matches_creator = !caller.is_empty() && caller == expected;
                tr.close_senders
                    .push((self.path.clone(), caller, matches_creator));
                if !matches_creator {
                    return Err(zbus::fdo::Error::AccessDenied(
                        "cross-connection Session.Close rejected".to_owned(),
                    ));
                }
                Ok(())
            }
        }

        struct SameSenderScreenCast {
            trace: Arc<Mutex<PortalTrace>>,
        }

        #[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
        impl SameSenderScreenCast {
            #[zbus(property)]
            async fn available_cursor_modes(&self) -> u32 {
                7
            }

            async fn create_session(
                &self,
                options: HashMap<String, OwnedValue>,
                #[zbus(header)] hdr: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> zbus::fdo::Result<OwnedObjectPath> {
                let sender = hdr.sender().unwrap().as_str().to_owned();
                let tok = options
                    .get("handle_token")
                    .and_then(|v| v.downcast_ref::<String>().ok())
                    .unwrap();
                let req_path = portal_request_path_for_sender(&sender, &tok);
                let seq = {
                    let mut tr = self.trace.lock().unwrap();
                    tr.seq += 1;
                    tr.creator_senders.push(sender.clone());
                    tr.seq
                };
                let sess_path = format!("/org/freedesktop/portal/desktop/session/mock/sc_{seq}");
                let mut results: HashMap<String, Value<'_>> = HashMap::new();
                results.insert("session_handle".to_owned(), Value::from(sess_path));
                conn.emit_signal(
                    Some(sender.as_str()),
                    req_path.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, results),
                )
                .await
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
                OwnedObjectPath::try_from(req_path)
                    .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
            }

            async fn select_sources(
                &self,
                _session_handle: zbus::zvariant::ObjectPath<'_>,
                options: HashMap<String, OwnedValue>,
                #[zbus(header)] hdr: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> zbus::fdo::Result<OwnedObjectPath> {
                let sender = hdr.sender().unwrap().as_str();
                let expected = self
                    .trace
                    .lock()
                    .unwrap()
                    .creator_senders
                    .last()
                    .cloned()
                    .unwrap();
                assert_eq!(
                    sender, expected,
                    "SelectSources must use creating connection"
                );
                let tok = options
                    .get("handle_token")
                    .and_then(|v| v.downcast_ref::<String>().ok())
                    .unwrap();
                let req_path = portal_request_path_for_sender(sender, &tok);
                let results: HashMap<String, Value<'_>> = HashMap::new();
                conn.emit_signal(
                    Some(sender),
                    req_path.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, results),
                )
                .await
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
                OwnedObjectPath::try_from(req_path)
                    .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
            }

            async fn start(
                &self,
                _session_handle: zbus::zvariant::ObjectPath<'_>,
                _parent_window: &str,
                options: HashMap<String, OwnedValue>,
                #[zbus(header)] hdr: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> zbus::fdo::Result<OwnedObjectPath> {
                let sender = hdr.sender().unwrap().as_str();
                let should_fail = {
                    let mut tr = self.trace.lock().unwrap();
                    let expected = tr.creator_senders.last().cloned().unwrap();
                    assert_eq!(sender, expected, "Start must use creating connection");
                    let f = tr.fail_next_start;
                    tr.fail_next_start = false;
                    f
                };
                let tok = options
                    .get("handle_token")
                    .and_then(|v| v.downcast_ref::<String>().ok())
                    .unwrap();
                let req_path = portal_request_path_for_sender(sender, &tok);
                let code = if should_fail { 1u32 } else { 0u32 };
                let streams: Vec<(u32, HashMap<String, OwnedValue>)> =
                    vec![(4242u32, HashMap::new())];
                let mut results: HashMap<String, Value<'_>> = HashMap::new();
                if !should_fail {
                    results.insert("streams".to_owned(), Value::from(streams));
                }
                conn.emit_signal(
                    Some(sender),
                    req_path.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(code, results),
                )
                .await
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
                OwnedObjectPath::try_from(req_path)
                    .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
            }

            async fn open_pipe_wire_remote(
                &self,
                _session_handle: zbus::zvariant::ObjectPath<'_>,
                _options: HashMap<String, OwnedValue>,
                #[zbus(header)] hdr: zbus::message::Header<'_>,
            ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
                let sender = hdr.sender().unwrap().as_str();
                let expected = self
                    .trace
                    .lock()
                    .unwrap()
                    .creator_senders
                    .last()
                    .cloned()
                    .unwrap();
                assert_eq!(
                    sender, expected,
                    "OpenPipeWireRemote must use creating connection"
                );
                let mut fds = [0i32; 2];
                if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                    return Err(zbus::fdo::Error::Failed("pipe2 failed".to_owned()));
                }
                unsafe {
                    libc::close(fds[1]);
                }
                Ok(zbus::zvariant::OwnedFd::from(unsafe {
                    OwnedFd::from_raw_fd(fds[0])
                }))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let dbus = LocalDbusDaemon::start(tmp.path())
            .expect("dbus-daemon is required for Portal same-connection test");
        let trace = Arc::new(Mutex::new(PortalTrace::default()));

        let mut builder = zbus::connection::Builder::address(dbus.address.as_str())
            .unwrap()
            .name("org.freedesktop.portal.Desktop")
            .unwrap()
            .serve_at(
                "/org/freedesktop/portal/desktop",
                SameSenderScreenCast {
                    trace: Arc::clone(&trace),
                },
            )
            .unwrap();
        for seq in 1..=2u32 {
            let sess_path = format!("/org/freedesktop/portal/desktop/session/mock/sc_{seq}");
            builder = builder
                .serve_at(
                    sess_path.clone(),
                    SameSenderSession {
                        path: sess_path,
                        trace: Arc::clone(&trace),
                    },
                )
                .unwrap();
        }
        let server_conn = builder.build().await.unwrap();
        let dbus_proxy = zbus::fdo::DBusProxy::new(&server_conn).await.unwrap();

        // 1) 正常打开 Portal 会话：打开返回后原 D-Bus 连接 (`creator_sender`) 必须在总线继续存活！
        let bus_addr = dbus.address.clone();
        let info = tokio::task::spawn_blocking(move || {
            open_portal_screencast_session_with_bus_address(Some(bus_addr), true, true, None)
        })
        .await
        .unwrap()
        .expect("Portal ScreenCast open must succeed");
        assert_eq!(info.node_id, 4242);

        let creator_1 = trace.lock().unwrap().creator_senders[0].clone();
        let still_alive = dbus_proxy
            .name_has_owner(creator_1.as_str().try_into().unwrap())
            .await
            .unwrap();
        assert!(
            still_alive,
            "creating D-Bus connection {creator_1} MUST remain alive while PortalSessionGuard is held"
        );
        assert!(trace.lock().unwrap().close_senders.is_empty());

        // Drop `PortalSessionGuard`：`Session.Close` 必须通过完全相同的 `creator_1` 发起，随后连接优雅退出。
        let guard = info.guard;
        tokio::task::spawn_blocking(move || drop(guard))
            .await
            .unwrap();
        {
            let tr = trace.lock().unwrap();
            assert_eq!(tr.close_senders.len(), 1);
            assert_eq!(
                tr.close_senders[0],
                (
                    "/org/freedesktop/portal/desktop/session/mock/sc_1".to_owned(),
                    creator_1.clone(),
                    true,
                ),
                "Session.Close must run on the exact same creating D-Bus connection"
            );
        }

        // 2) `Start` 被用户取消时，`open_portal_screencast_on_connection` 同样必须在同一创建连接上回滚 `Session.Close`！
        trace.lock().unwrap().fail_next_start = true;
        let bus_addr_fail = dbus.address.clone();
        let fail_res = tokio::task::spawn_blocking(move || {
            open_portal_screencast_session_with_bus_address(Some(bus_addr_fail), true, false, None)
        })
        .await
        .unwrap();
        assert!(fail_res.is_err());
        {
            let tr = trace.lock().unwrap();
            let creator_2 = tr.creator_senders[1].clone();
            assert_eq!(tr.close_senders.len(), 2);
            assert_eq!(
                tr.close_senders[1],
                (
                    "/org/freedesktop/portal/desktop/session/mock/sc_2".to_owned(),
                    creator_2,
                    true,
                ),
                "failed Start must roll back Session.Close on the same creating D-Bus connection"
            );
        }
    }

    #[test]
    fn open_wayland_tiers_drops_failed_tier1_connection_before_tier2_and_reuses_clean_connection_for_tier2_only()
     {
        use crate::capabilities::{encode_wl_message, encode_wl_string};
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::AtomicU32;

        let Ok(ctx) = VulkanGpuContext::new_default() else {
            return;
        };

        fn push_global(out: &mut Vec<u8>, reg_id: u32, name: u32, iface: &str, ver: u32) {
            let mut body = Vec::new();
            body.extend_from_slice(&name.to_ne_bytes());
            encode_wl_string(&mut body, iface);
            body.extend_from_slice(&ver.to_ne_bytes());
            encode_wl_message(out, reg_id, 0, &body);
        }

        fn push_output_name(out: &mut Vec<u8>, out_id: u32, name: &str) {
            let mut nm = Vec::new();
            encode_wl_string(&mut nm, name);
            encode_wl_message(out, out_id, 4, &nm);
            encode_wl_message(out, out_id, 2, &[]); // done
        }

        let tmp = tempfile::tempdir().unwrap();
        let wl_sock = tmp.path().join("mock-wayland-tier-fallback");
        let listener = UnixListener::bind(&wl_sock).unwrap();
        listener.set_nonblocking(true).unwrap();

        let advertise_tier1 = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let accept_count = Arc::new(AtomicU32::new(0));
        let closed_conns = Arc::new(AtomicU32::new(0));
        let tier2_saw_conn1_closed = Arc::new(AtomicBool::new(false));

        let adv_t1_bg = Arc::clone(&advertise_tier1);
        let stop_bg = Arc::clone(&stop);
        let accepts_bg = Arc::clone(&accept_count);
        let closed_bg = Arc::clone(&closed_conns);
        let saw_closed_bg = Arc::clone(&tier2_saw_conn1_closed);

        let srv = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        let idx = accepts_bg.fetch_add(1, Ordering::AcqRel) + 1;
                        if idx == 2 && closed_bg.load(Ordering::Acquire) >= 1 {
                            saw_closed_bg.store(true, Ordering::Release);
                        }
                        let stop_c = Arc::clone(&stop_bg);
                        let adv_c = Arc::clone(&adv_t1_bg);
                        let closed_c = Arc::clone(&closed_bg);
                        workers.push(thread::spawn(move || {
                            let _ = conn.set_read_timeout(Some(Duration::from_millis(20)));
                            let mut buf = Vec::new();
                            let mut rb = [0u8; 2048];
                            let mut registries = Vec::new();
                            let mut capture_mgr_id = 0u32;
                            while !stop_c.load(Ordering::Acquire) {
                                match conn.read(&mut rb) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        buf.extend_from_slice(&rb[..n]);
                                        let mut reply = Vec::new();
                                        let mut off = 0usize;
                                        while off + 8 <= buf.len() {
                                            let obj = u32::from_ne_bytes(
                                                buf[off..off + 4].try_into().unwrap(),
                                            );
                                            let word = u32::from_ne_bytes(
                                                buf[off + 4..off + 8].try_into().unwrap(),
                                            );
                                            let sz = (word >> 16) as usize;
                                            let op = (word & 0xFFFF) as u16;
                                            if sz < 8 || off + sz > buf.len() {
                                                break;
                                            }
                                            let body = &buf[off + 8..off + sz];
                                            off += sz;

                                            if obj == 1 && op == 1 {
                                                let reg_id = u32::from_ne_bytes(
                                                    body[0..4].try_into().unwrap(),
                                                );
                                                registries.push(reg_id);
                                                push_global(&mut reply, reg_id, 1, "wl_shm", 1);
                                                push_global(&mut reply, reg_id, 2, "wl_output", 4);
                                                push_global(
                                                    &mut reply,
                                                    reg_id,
                                                    3,
                                                    "zwlr_screencopy_manager_v1",
                                                    3,
                                                );
                                                if adv_c.load(Ordering::Acquire) {
                                                    push_global(
                                                        &mut reply,
                                                        reg_id,
                                                        4,
                                                        "ext_output_image_capture_source_manager_v1",
                                                        1,
                                                    );
                                                    push_global(
                                                        &mut reply,
                                                        reg_id,
                                                        5,
                                                        "ext_image_copy_capture_manager_v1",
                                                        1,
                                                    );
                                                }
                                            } else if obj == 1 && op == 0 {
                                                let cb = u32::from_ne_bytes(
                                                    body[0..4].try_into().unwrap(),
                                                );
                                                encode_wl_message(
                                                    &mut reply,
                                                    cb,
                                                    0,
                                                    &0u32.to_ne_bytes(),
                                                );
                                            } else if registries.contains(&obj) && op == 0 {
                                                let gname = u32::from_ne_bytes(
                                                    body[0..4].try_into().unwrap(),
                                                );
                                                let new_id = u32::from_ne_bytes(
                                                    body[body.len() - 4..].try_into().unwrap(),
                                                );
                                                if gname == 2 {
                                                    push_output_name(&mut reply, new_id, "DP-1");
                                                } else if gname == 5 {
                                                    capture_mgr_id = new_id;
                                                }
                                            } else if capture_mgr_id != 0
                                                && obj == capture_mgr_id
                                                && op == 1
                                            {
                                                // create_session(session: new_id, source: object, options: uint)
                                                // -> 立即返回 ext_image_copy_capture_session_v1::stopped (opcode 4) 模拟 Tier 1 半途建会话失败
                                                let sess_id = u32::from_ne_bytes(
                                                    body[0..4].try_into().unwrap(),
                                                );
                                                encode_wl_message(&mut reply, sess_id, 4, &[]);
                                            }
                                        }
                                        if off > 0 {
                                            buf.drain(0..off);
                                        }
                                        if !reply.is_empty() && conn.write_all(&reply).is_err() {
                                            break;
                                        }
                                    }
                                    Err(e)
                                        if matches!(
                                            e.kind(),
                                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                        ) => {}
                                    Err(_) => break,
                                }
                            }
                            closed_c.fetch_add(1, Ordering::AcqRel);
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        let cfg = DesktopCaptureConfig::default();
        let sock_for_conn = wl_sock.clone();
        let connector = move || {
            let s = UnixStream::connect(&sock_for_conn).map_err(DesktopCaptureError::Io)?;
            Connection::from_socket(s)
                .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))
        };

        // Case A: Tier 1 创建 source/session 后收到 stopped 失败回退 Tier 2：
        // 第 1 条被污染的 Wayland 连接必须在回退前关闭释放（closed_conns >= 1），Tier 2 在全新的第 2 条连接上打开
        let mut errs = Vec::new();
        let src_a = DesktopCaptureSource::open_wayland_tiers_with_connector(
            &ctx, &cfg, &mut errs, &connector,
        )
        .expect("Tier 1 失败后应平滑回退至干净连接的 Tier 2");
        assert_eq!(src_a.tier(), DesktopCaptureTier::WlrScreencopy);
        assert_eq!(accept_count.load(Ordering::Acquire), 2);
        let deadline = Instant::now() + Duration::from_millis(200);
        while closed_conns.load(Ordering::Acquire) < 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            closed_conns.load(Ordering::Acquire),
            1,
            "Tier 2 仍存活期间，失败的 Tier 1 连接必须已彻底关闭，不残留半建对象"
        );
        let _ = saw_closed_bg;
        drop(src_a);
        while closed_conns.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }

        // Case B: 合成器仅支持 Tier 2（无 Tier 1 全局）时，未污染的初始连接直接按值移交给 Tier 2（仅 1 次建连）
        advertise_tier1.store(false, Ordering::Release);
        accept_count.store(0, Ordering::Release);
        let mut errs_b = Vec::new();
        let src_b = DesktopCaptureSource::open_wayland_tiers_with_connector(
            &ctx,
            &cfg,
            &mut errs_b,
            &connector,
        )
        .expect("仅 Tier 2 可用时应直接复用初始连接成功打开");
        assert_eq!(src_b.tier(), DesktopCaptureTier::WlrScreencopy);
        assert_eq!(
            accept_count.load(Ordering::Acquire),
            1,
            "仅 Tier 2 可用时必须复用单次探测连接，不重复建连"
        );
        drop(src_b);

        stop.store(true, Ordering::Release);
        let _ = srv.join();
    }
}
