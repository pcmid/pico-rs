use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use pico_ipc::time::MonotonicNs;
use wayland_client::WEnum;
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1, ext_image_copy_capture_manager_v1,
};

use super::ext_dispatch::{
    ExtConstraints, ExtFrameOutcome, ExtSessionKind, pick_cursor_shm_format,
};
use super::ext_session::{ExtBufferPool, ExtWaylandSession};
use super::types::{
    CaptureSlotLease, CapturedDesktopFrame, CapturedFrameBacking, DesktopCaptureError,
    DesktopCaptureTier, LatestMailbox,
};
use super::wayland_common::{
    ShmBufferSlot, dispatch_wayland_with_timeout, dispatch_wayland_with_timeout_and_wake,
    transform_requires_flip_y,
};
use crate::cursor_style::{CursorBitmapSample, CursorObservation};

impl ExtWaylandSession {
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
            target: super::LOG_TARGET,
            paint_cursors,
            "reconfigured ext-image-copy-capture-v1 MainVideo paint_cursors without resetting stream"
        );
        self.rebuild_buffer_pool()
    }

    pub(super) fn run_capture_loop(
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
