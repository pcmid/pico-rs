use pico_ipc::time::MonotonicNs;
use wayland_client::globals::GlobalListContents;
use wayland_client::protocol::{
    wl_buffer, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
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

use super::types::DamageRect;
use super::wayland_common::{WaylandOutputEntry, combine_wayland_monotonic_ns};
use crate::cursor_style::{CursorObservation, CursorObserver, CursorPixelFormat};

// =============================================================================
// 第一优先级：原生 Wayland `ext-image-copy-capture-v1` + `zwp_linux_dmabuf_v1`
// =============================================================================

#[derive(Default)]
pub(super) struct ExtConstraints {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) dmabuf_formats: Vec<(u32, Vec<u64>)>,
    pub(super) shm_formats: Vec<wl_shm::Format>,
    pub(super) done: bool,
    pub(super) stopped: bool,
    pub(super) updated_since_alloc: bool,
}

#[derive(Default)]
pub(super) struct ExtFrameOutcome {
    pub(super) transform: Option<WEnum<wl_output::Transform>>,
    pub(super) damage: Vec<DamageRect>,
    pub(super) presentation_time: Option<MonotonicNs>,
    pub(super) ready: bool,
    pub(super) failed: Option<WEnum<ext_image_copy_capture_frame_v1::FailureReason>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExtSessionKind {
    MainVideo,
    PointerCursor,
}

pub(super) fn pick_cursor_shm_format(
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

pub(super) struct ExtCaptureState {
    pub(super) outputs: Vec<WaylandOutputEntry>,
    pub(super) pointer: Option<wl_pointer::WlPointer>,
    pub(super) constraints: ExtConstraints,
    pub(super) frame_outcome: ExtFrameOutcome,
    pub(super) cursor_constraints: ExtConstraints,
    pub(super) cursor_frame_outcome: ExtFrameOutcome,
    pub(super) cursor_entered: bool,
    pub(super) cursor_leave_pending: bool,
    pub(super) cursor_pending_hotspot: (i32, i32),
    pub(super) cursor_active_hotspot: (i32, i32),
    pub(super) cursor_observer: Option<CursorObserver>,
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
