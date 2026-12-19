use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use pico_ipc::time::MonotonicNs;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};

use super::types::{
    CaptureSlotLease, CapturedDesktopFrame, CapturedFrameBacking, DamageRect, DesktopCaptureConfig,
    DesktopCaptureError, DesktopCaptureTier, map_drm_fourcc_to_vk_format,
};
use super::wayland_common::{
    DmaBufCaptureSlot, ShmBufferSlot, WaylandOutputEntry, combine_wayland_monotonic_ns,
    create_dmabuf_wl_buffer, dispatch_wayland_with_timeout,
};
use crate::gpu_vulkan::VulkanGpuContext;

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

pub(super) struct WlrScreencopyBackend {
    ctx: Arc<VulkanGpuContext>,
    conn: Connection,
    queue: EventQueue<WlrCaptureState>,
    state: WlrCaptureState,
    manager: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    manager_version: u32,
    selected_output: wl_output::WlOutput,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    shm: Option<wl_shm::WlShm>,
    pub(super) paint_cursors: bool,
    cached_dmabuf: Option<(u32, DmaBufCaptureSlot)>,
    cached_shm: Option<(wl_shm::Format, ShmBufferSlot)>,
}

impl WlrScreencopyBackend {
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

    pub(super) fn capture_next_frame(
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
