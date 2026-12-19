use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ash::vk;
use pico_ipc::time::MonotonicNs;
use pipewire as pw;
use pipewire::spa::buffer::DataType;
use pipewire::spa::param::video::VideoFormat;
use pipewire::spa::pod::Pod;
use pipewire::spa::utils::Direction;

use super::pipewire_pod::{
    PipeWireFormatOffer, build_pipewire_buffers_param_pod, build_pipewire_enum_format_pods,
    build_pipewire_fixated_modifier_pod, build_pipewire_meta_cursor_param_pod, dup_fd_cloexec,
    map_spa_video_format_to_vk, parse_pipewire_negotiated_format_pod,
};
use super::portal::{PortalSessionGuard, open_portal_screencast_session};
use super::types::{
    CapturedDesktopFrame, CapturedFrameBacking, DesktopCaptureConfig, DesktopCaptureError,
    DesktopCaptureTier, LatestMailbox, RestoreTokenStore,
};
use super::{PipeWireCursorVisibilityTracker, PipeWireDmaBufSlotCache};
use crate::cursor_style::CursorObserver;
use crate::gpu_vulkan::VulkanGpuContext;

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

pub(super) struct XdgPortalPipeWireBackend {
    portal_guard: Option<PortalSessionGuard>,
    quit_tx: pw::channel::Sender<()>,
    mailbox: Arc<LatestMailbox<PipeWireVideoSample>>,
    dmabuf_cache: PipeWireDmaBufSlotCache,
    worker: Option<JoinHandle<()>>,
}

impl XdgPortalPipeWireBackend {
    pub(super) fn open(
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
    pub(super) fn open_existing_pipewire_node(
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

    pub(super) fn capture_next_frame(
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
