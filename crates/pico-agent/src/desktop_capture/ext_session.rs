use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_seat, wl_shm};
use wayland_client::{Connection, EventQueue};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1, ext_output_image_capture_source_manager_v1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_cursor_session_v1, ext_image_copy_capture_frame_v1,
    ext_image_copy_capture_manager_v1, ext_image_copy_capture_session_v1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1;

use super::ext_dispatch::{ExtCaptureState, ExtConstraints, ExtFrameOutcome, ExtSessionKind};
use super::types::{
    CapturedDesktopFrame, DesktopCaptureConfig, DesktopCaptureError, LatestMailbox, WakeEventFd,
    map_drm_fourcc_to_vk_format,
};
use super::wayland_common::{
    DmaBufCaptureSlot, ShmBufferSlot, WaylandOutputEntry, create_dmabuf_wl_buffer,
    dispatch_wayland_with_timeout, map_wl_shm_format_to_vk,
};
use crate::cursor_style::{CursorObserver, CursorPixelFormat};
use crate::gpu_vulkan::VulkanGpuContext;

pub(super) enum ExtBufferPool {
    DmaBuf {
        slots: Vec<DmaBufCaptureSlot>,
        next_slot: usize,
    },
    Shm {
        slot: ShmBufferSlot,
    },
}

pub(super) struct ExtWaylandSession {
    pub(super) ctx: Arc<VulkanGpuContext>,
    pub(super) conn: Connection,
    pub(super) queue: EventQueue<ExtCaptureState>,
    pub(super) state: ExtCaptureState,
    pub(super) dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    pub(super) shm: Option<wl_shm::WlShm>,
    pub(super) seat: Option<wl_seat::WlSeat>,
    pub(super) source_mgr:
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    pub(super) capture_mgr: ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
    pub(super) source: ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    pub(super) session: ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
    pub(super) paint_cursors: bool,
    pub(super) slot_count: usize,
    pub(super) pool: Option<ExtBufferPool>,
    pub(super) active_frame: Option<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1>,
    pub(super) active_slot_index: Option<usize>,
    pub(super) cursor_observer: Option<CursorObserver>,
    pub(super) cursor_session:
        Option<ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1>,
    pub(super) cursor_capture_session:
        Option<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1>,
    pub(super) cursor_shm: Option<(ShmBufferSlot, CursorPixelFormat)>,
    pub(super) cursor_frame: Option<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1>,
    pub(super) wake_fd: Arc<WakeEventFd>,
}

impl ExtWaylandSession {
    pub(super) fn open_with_connection(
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

    pub(super) fn rebuild_buffer_pool(&mut self) -> Result<(), DesktopCaptureError> {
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

    pub(super) fn try_issue_next_capture(&mut self) -> Result<bool, DesktopCaptureError> {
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
pub(super) struct ExtImageCopyCaptureBackend {
    mailbox: Arc<LatestMailbox<CapturedDesktopFrame>>,
    stop_flag: Arc<AtomicBool>,
    desired_paint_cursors: Arc<AtomicBool>,
    pub(super) wake_fd: Arc<WakeEventFd>,
    worker: Option<JoinHandle<()>>,
}

impl ExtImageCopyCaptureBackend {
    pub(super) fn open(
        ctx: Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
    ) -> Result<Self, DesktopCaptureError> {
        let conn = Connection::connect_to_env()
            .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))?;
        Self::open_with_connection(conn, ctx, config)
    }

    pub(super) fn open_with_connection(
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

    pub(super) fn set_paint_cursors(&mut self, paint_cursors: bool) {
        if self
            .desired_paint_cursors
            .swap(paint_cursors, Ordering::AcqRel)
            != paint_cursors
        {
            self.wake_fd.signal();
        }
    }

    pub(super) fn capture_next_frame(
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
