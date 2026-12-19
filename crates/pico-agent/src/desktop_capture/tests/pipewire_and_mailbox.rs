use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicUsize;

use super::super::*;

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
            10, 20, 30, 0, 40, 50, 60, 0, 255, 255, 255, 255, 0, 0, 0, 0, // row 0 (padded)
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
