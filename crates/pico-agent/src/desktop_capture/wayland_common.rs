use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use ash::vk;
use pico_ipc::time::MonotonicNs;
use wayland_client::protocol::{wl_buffer, wl_output, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1,
};

use super::types::{DesktopCaptureError, WakeEventFd};
use crate::gpu_vulkan::ExportedDmaBufImage;

/// 映射 `wl_shm::Format` 到对应的 Vulkan 格式与是否需要交换 R/B 通道。
pub(super) fn map_wl_shm_format_to_vk(fmt: wl_shm::Format) -> Option<(vk::Format, bool)> {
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

pub(super) fn combine_wayland_monotonic_ns(
    tv_sec_hi: u32,
    tv_sec_lo: u32,
    tv_nsec: u32,
) -> MonotonicNs {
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

pub(super) fn transform_requires_flip_y(transform: WEnum<wl_output::Transform>) -> bool {
    matches!(transform, WEnum::Value(wl_output::Transform::Flipped180))
}

/// 对 Wayland 连接执行带严格超时的事件分派，首轮 `dispatch_pending` 后立刻复查完成条件，
/// 避免事件已在首轮处理完毕却仍继续阻塞等待/超时。
pub(super) fn dispatch_wayland_with_timeout<S, F>(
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

pub(super) fn dispatch_wayland_with_timeout_and_wake<S, F>(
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
pub(super) struct ShmBufferSlot {
    fd: OwnedFd,
    mmap_ptr: *mut u8,
    size: usize,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) stride: u32,
    pub(super) vk_format: vk::Format,
    pub(super) swap_rb: bool,
    pool: wl_shm_pool::WlShmPool,
    pub(super) buffer: wl_buffer::WlBuffer,
}

// SAFETY: `ShmBufferSlot` 仅由所属采集后端独占访问，Drop 时先销毁 Wayland 对象再 munmap。
unsafe impl Send for ShmBufferSlot {}

impl ShmBufferSlot {
    pub(super) fn create<S>(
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

    pub(super) fn copy_pixels(&self) -> Vec<u8> {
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
pub(super) struct DmaBufCaptureSlot {
    pub(super) exported: Arc<ExportedDmaBufImage>,
    pub(super) wl_buffer: wl_buffer::WlBuffer,
    pub(super) swap_rb: bool,
    pub(super) in_use: Arc<AtomicBool>,
    pub(super) ever_captured: bool,
}

impl Drop for DmaBufCaptureSlot {
    fn drop(&mut self) {
        self.wl_buffer.destroy();
    }
}

pub(super) fn create_dmabuf_wl_buffer<S>(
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

#[derive(Clone, Debug)]
pub(super) struct WaylandOutputEntry {
    pub(super) output: wl_output::WlOutput,
    pub(super) name: Option<String>,
}
