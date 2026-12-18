//! Stage A isolated unit & integration tests:
//! - Cross-compositor real capability probing (Wayland globals, compositor virtual-output IPCs,
//!   read-only `/dev/uinput` access check, and zero-side-effect ambient read-only probe);
//! - In-memory Wayland virtual pointer (v2 output-bound) + virtual keyboard (memfd XKB keymap +
//!   modifiers) roundtrip and anti-stuck-key release over `UnixStream::pair()` (NEVER touches host `wayland-1`);
//! - In-memory `reis::eis` server <-> `EiInputClient` handshake, capability bind, input injection,
//!   and anti-stuck-key release over `UnixStream::pair()`;
//! - Multi-monitor coordinate mapping, modifier state machine, and `/dev/uinput` UAPI layout checks
//!   (NEVER opens real `/dev/uinput`);
//! - `DaemonCore` E2E routing of `MotionEvent`, `XRShellInputButtonEvent`, `InputDeviceEvent`,
//!   `desktop_remote_input` toggle gating + stuck-key release, and deduplicated `MouseCursorStyleEvent`;
//! - XCursor binary parsing, multi-format pixel normalization, geometric fallback classifier,
//!   bounded cache, read-only system theme validation, and Portal cursor-mode / PipeWire MetaCursor pod tests.

use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pico_agent::capabilities::{
    PhysicalDisplayInfo, encode_wl_message, encode_wl_string, probe_host_capabilities,
    probe_hyprland_virtual_output_ipc_socket, probe_niri_virtual_output_ipc_socket,
    probe_sway_virtual_output_ipc_socket, probe_uinput_writable_at, probe_wayland_socket,
};
use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
use pico_agent::cursor_style::{
    CursorBitmapSample, CursorObservation, CursorPixelFormat, CursorStyleClassifier,
    CursorStyleDeduplicator, MultiDisplayCursorStyleTracker, XCursorImage,
    classify_cursor_geometry, normalize_cursor_to_premul_rgba, parse_xcursor_bytes,
};
use pico_agent::daemon_core::{DaemonCore, DesktopCursorStyleUpdate};
use pico_agent::desktop_capture::{
    build_pipewire_meta_cursor_param_pod, portal_request_path_for_sender, select_portal_cursor_mode,
};
use pico_agent::desktop_input::{
    DesktopInputBackend, DesktopInputInjector, DesktopInputTier, DisplayTargetGeometry,
    EiInputClient, PortalRemoteDesktopBackend, PressedInputState, UI_ABS_SETUP, UI_DEV_SETUP,
    UinputAbsSetup, UinputSetup, WaylandVirtualInputBackend, XKB_MOD_CONTROL, XKB_MOD_LOCK,
    XKB_MOD_MOD1, XKB_MOD_MOD2, XKB_MOD_MOD4, XKB_MOD_SHIFT, map_display_norm_to_bounding_box,
    map_norm_to_u32_extent, normalize_motion_scroll_detents, standard_us_evdev_xkb_keymap,
};
use pico_agent::protocol_session::{TransportInboundEvent, attach_tcp_stream, generate_prc1_token};
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event, encode_ch1_mux_frame};
use pico_protocol::frame::try_decode_mux_frame;
use pico_protocol::input::evdev::{
    BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, KEY_A, KEY_CAPSLOCK, KEY_ENTER, KEY_LEFTALT, KEY_LEFTCTRL,
    KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_NUMLOCK,
};
use pico_protocol::input::{
    MOTION_AXIS_HSCROLL, MOTION_AXIS_VSCROLL, MouseCursorStyle, PICO_WHEEL_UNITS_PER_DETENT,
};
use pico_protocol::messages::{
    InputDeviceEvent, InputDeviceType, MOTION_ACTION_DOWN, MOTION_ACTION_HOVER_EXIT,
    MOTION_ACTION_HOVER_MOVE, MOTION_ACTION_SCROLL, MOTION_ACTION_UP, MotionEvent,
    XR_SHELL_SOURCE_CONTROLLER_BUTTON, XR_SHELL_SOURCE_DISPLAY_REGION, XrShellInputButtonEvent,
};
use reis::{PendingRequestResult, eis, handshake::EisHandshaker};
use tokio::sync::mpsc;

/// Build a synthetic valid XCursor (`"Xcur"`) binary buffer for isolated unit tests.
fn encode_test_xcursor_bytes(images: &[XCursorImage]) -> Vec<u8> {
    const XCUR_MAGIC: &[u8; 4] = b"Xcur";
    const XCUR_IMAGE_TYPE: u32 = 0xfffd_0002;
    let header_size = 16u32;
    let ntoc = images.len() as u32;
    let toc_size = images.len() * 12;
    let mut pos = (header_size as usize) + toc_size;

    let mut out = Vec::new();
    out.extend_from_slice(XCUR_MAGIC);
    out.extend_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(&0x0001_0000u32.to_le_bytes());
    out.extend_from_slice(&ntoc.to_le_bytes());

    for img in images {
        out.extend_from_slice(&XCUR_IMAGE_TYPE.to_le_bytes());
        out.extend_from_slice(&img.nominal_size.to_le_bytes());
        out.extend_from_slice(&(pos as u32).to_le_bytes());
        pos += 36 + img.bgra_premul.len();
    }

    for img in images {
        out.extend_from_slice(&36u32.to_le_bytes());
        out.extend_from_slice(&XCUR_IMAGE_TYPE.to_le_bytes());
        out.extend_from_slice(&img.nominal_size.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&img.width.to_le_bytes());
        out.extend_from_slice(&img.height.to_le_bytes());
        out.extend_from_slice(&img.xhot.to_le_bytes());
        out.extend_from_slice(&img.yhot.to_le_bytes());
        out.extend_from_slice(&img.delay_ms.to_le_bytes());
        out.extend_from_slice(&img.bgra_premul);
    }

    out
}

// =============================================================================
// 1. Cross-compositor capability probing (isolated mock sockets + read-only host check)
// =============================================================================

fn spawn_mock_wayland_registry_server(
    socket_path: &Path,
    globals: Vec<(u32, &'static str, u32)>,
) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(socket_path).expect("bind mock Wayland socket");
    thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buf = [0u8; 1024];
        let mut recv = Vec::new();
        while recv.len() < 24 {
            let Ok(n) = stream.read(&mut buf) else {
                return;
            };
            if n == 0 {
                return;
            }
            recv.extend_from_slice(&buf[..n]);
        }
        // Parse get_registry (obj=1, op=1) and sync (obj=1, op=0)
        let mut registry_id = 2u32;
        let mut callback_id = 3u32;
        let mut off = 0usize;
        while off + 8 <= recv.len() {
            let obj = u32::from_ne_bytes(recv[off..off + 4].try_into().unwrap());
            let word = u32::from_ne_bytes(recv[off + 4..off + 8].try_into().unwrap());
            let op = (word & 0xffff) as u16;
            let sz = (word >> 16) as usize;
            if sz < 8 || off + sz > recv.len() {
                break;
            }
            if obj == 1 && op == 1 && sz >= 12 {
                registry_id = u32::from_ne_bytes(recv[off + 8..off + 12].try_into().unwrap());
            } else if obj == 1 && op == 0 && sz >= 12 {
                callback_id = u32::from_ne_bytes(recv[off + 8..off + 12].try_into().unwrap());
            }
            off += sz;
        }

        let mut reply = Vec::new();
        for (name, iface, version) in globals {
            let mut body = Vec::new();
            body.extend_from_slice(&name.to_ne_bytes());
            encode_wl_string(&mut body, iface);
            body.extend_from_slice(&version.to_ne_bytes());
            encode_wl_message(&mut reply, registry_id, 0, &body);
        }
        encode_wl_message(&mut reply, callback_id, 0, &0u32.to_ne_bytes());
        let _ = stream.write_all(&reply);
    })
}

#[test]
fn capabilities_probe_wayland_virtual_input_and_evdev_read_only() {
    use pico_agent::host_input_capture::{
        EvdevDeviceHandle, EvdevDeviceInfo, EvdevGrabResult, EvdevInputId, EvdevSystem,
        RawEvdevEvent, probe_evdev_input_capture_with_system,
    };

    let dir = tempfile::tempdir().unwrap();

    // Full Wayland native protocol set (image-copy-capture + virtual pointer + virtual keyboard + clipboard)
    let full_sock = dir.path().join("wl-full.sock");
    let srv_full = spawn_mock_wayland_registry_server(
        &full_sock,
        vec![
            (1, "ext_image_copy_capture_manager_v1", 1),
            (2, "ext_output_image_capture_source_manager_v1", 1),
            (3, "zwlr_virtual_pointer_manager_v1", 2),
            (4, "zwp_virtual_keyboard_manager_v1", 1),
            (5, "wl_data_device_manager", 3),
        ],
    );
    let res_full = probe_wayland_socket(&full_sock);
    srv_full.join().unwrap();

    assert!(res_full.connected);
    assert!(res_full.wayland_image_copy_capture);
    assert!(res_full.wayland_virtual_pointer);
    assert!(res_full.wayland_virtual_keyboard);
    assert!(res_full.has_clipboard_protocol);

    // Partial set: virtual pointer only, no virtual keyboard
    let partial_sock = dir.path().join("wl-partial.sock");
    let srv_partial = spawn_mock_wayland_registry_server(
        &partial_sock,
        vec![(1, "zwlr_virtual_pointer_manager_v1", 1)],
    );
    let res_partial = probe_wayland_socket(&partial_sock);
    srv_partial.join().unwrap();

    assert!(res_partial.connected);
    assert!(res_partial.wayland_virtual_pointer);
    assert!(!res_partial.wayland_virtual_keyboard);

    // Read-only evdev capability probe (NEVER calls EVIOCGRAB):
    struct ProbeDev {
        info: EvdevDeviceInfo,
        grab_attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }
    impl EvdevDeviceHandle for ProbeDev {
        fn info(&self) -> &EvdevDeviceInfo {
            &self.info
        }
        fn raw_fd(&self) -> Option<std::os::unix::io::RawFd> {
            None
        }
        fn read_events(&mut self, _out: &mut Vec<RawEvdevEvent>) -> Result<(), i32> {
            Ok(())
        }
        fn set_grab(&mut self, _grab: bool) -> EvdevGrabResult {
            self.grab_attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            EvdevGrabResult::Acquired
        }
        fn query_pressed_keys(&self) -> Result<Vec<u16>, i32> {
            Ok(Vec::new())
        }
    }
    struct ProbeSys {
        devices: Vec<Result<EvdevDeviceInfo, i32>>,
        excluded: Vec<(u64, u64)>,
        grab_attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }
    impl EvdevSystem for ProbeSys {
        fn scan_device_paths(&mut self) -> Vec<String> {
            (0..self.devices.len())
                .map(|i| format!("/dev/input/event{i}"))
                .collect()
        }
        fn open_device(&mut self, path: &str) -> Result<Box<dyn EvdevDeviceHandle>, i32> {
            let idx: usize = path
                .strip_prefix("/dev/input/event")
                .unwrap()
                .parse()
                .unwrap();
            match &self.devices[idx] {
                Ok(info) => Ok(Box::new(ProbeDev {
                    info: info.clone(),
                    grab_attempts: std::sync::Arc::clone(&self.grab_attempts),
                })),
                Err(e) => Err(*e),
            }
        }
        fn extra_excluded_inodes(&self) -> std::collections::BTreeSet<(u64, u64)> {
            self.excluded.iter().copied().collect()
        }
    }

    let grabs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // 1) EACCES on all devices -> false
    let mut sys_eacces = ProbeSys {
        devices: vec![Err(libc::EACCES), Err(libc::EPERM)],
        excluded: Vec::new(),
        grab_attempts: std::sync::Arc::clone(&grabs),
    };
    assert!(!probe_evdev_input_capture_with_system(&mut sys_eacces));

    // 2) Only self virtual device (0x2d40:0x0001) and excluded inode -> false
    let mut sys_self_only = ProbeSys {
        devices: vec![
            Ok(EvdevDeviceInfo {
                path: "/dev/input/event0".to_owned(),
                name: "pico-rs virtual input".to_owned(),
                id: EvdevInputId {
                    bustype: 0x06,
                    vendor: 0x2d40,
                    product: 0x0001,
                    version: 1,
                },
                st_dev: 5,
                st_ino: 100,
                is_mouse: true,
                is_keyboard: true,
                has_rel_wheel_hi_res: false,
                has_rel_hwheel_hi_res: false,
            }),
            Ok(EvdevDeviceInfo {
                path: "/dev/input/event1".to_owned(),
                name: "renamed self device".to_owned(),
                id: EvdevInputId {
                    bustype: 0x06,
                    vendor: 0x1234,
                    product: 0x5678,
                    version: 1,
                },
                st_dev: 5,
                st_ino: 200,
                is_mouse: true,
                is_keyboard: false,
                has_rel_wheel_hi_res: false,
                has_rel_hwheel_hi_res: false,
            }),
        ],
        excluded: vec![(5, 200)],
        grab_attempts: std::sync::Arc::clone(&grabs),
    };
    assert!(!probe_evdev_input_capture_with_system(&mut sys_self_only));

    // 3) Readable keyd virtual pointer (BUS_VIRTUAL 0fac:1ade) -> true, ZERO grabs!
    let mut sys_ok = ProbeSys {
        devices: vec![Ok(EvdevDeviceInfo {
            path: "/dev/input/event21".to_owned(),
            name: "keyd virtual pointer".to_owned(),
            id: EvdevInputId {
                bustype: 0x06,
                vendor: 0x0fac,
                product: 0x1ade,
                version: 1,
            },
            st_dev: 5,
            st_ino: 300,
            is_mouse: true,
            is_keyboard: false,
            has_rel_wheel_hi_res: false,
            has_rel_hwheel_hi_res: false,
        })],
        excluded: Vec::new(),
        grab_attempts: std::sync::Arc::clone(&grabs),
    };
    assert!(probe_evdev_input_capture_with_system(&mut sys_ok));
    assert_eq!(
        grabs.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "capability probe MUST NEVER call EVIOCGRAB"
    );
}

#[test]
fn capabilities_probe_compositor_virtual_output_ipc_hyprland_sway_niri_and_uinput_access() {
    let dir = tempfile::tempdir().unwrap();

    // 1) Mock Hyprland IPC socket answering `j/monitors` with JSON array
    let hypr_sock = dir.path().join("hypr.sock");
    let hypr_listener = UnixListener::bind(&hypr_sock).unwrap();
    let hypr_srv = thread::spawn(move || {
        if let Ok((mut s, _)) = hypr_listener.accept() {
            let mut req = [0u8; 64];
            let n = s.read(&mut req).unwrap_or(0);
            if &req[..n] == b"j/monitors" {
                let _ = s.write_all(br#"[{"id":0,"name":"DP-1","width":2560,"height":1440}]"#);
            }
        }
    });
    assert!(probe_hyprland_virtual_output_ipc_socket(&hypr_sock));
    hypr_srv.join().unwrap();

    // 2) Mock Sway i3-ipc socket answering GET_VERSION (type 7) as Sway
    let sway_sock = dir.path().join("sway.sock");
    let sway_listener = UnixListener::bind(&sway_sock).unwrap();
    let sway_srv = thread::spawn(move || {
        if let Ok((mut s, _)) = sway_listener.accept() {
            let mut hdr = [0u8; 14];
            if s.read_exact(&mut hdr).is_ok() && &hdr[..6] == b"i3-ipc" {
                let payload = br#"{"human_readable":"sway 1.10","variant":"sway","major":1}"#;
                let mut resp = Vec::new();
                resp.extend_from_slice(b"i3-ipc");
                resp.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                resp.extend_from_slice(&7u32.to_le_bytes());
                resp.extend_from_slice(payload);
                let _ = s.write_all(&resp);
            }
        }
    });
    assert!(probe_sway_virtual_output_ipc_socket(&sway_sock));
    sway_srv.join().unwrap();

    // 3) Mock X11 i3 socket answering GET_VERSION as i3 -> MUST return false
    let i3_sock = dir.path().join("i3.sock");
    let i3_listener = UnixListener::bind(&i3_sock).unwrap();
    let i3_srv = thread::spawn(move || {
        if let Ok((mut s, _)) = i3_listener.accept() {
            let mut hdr = [0u8; 14];
            if s.read_exact(&mut hdr).is_ok() {
                let payload = br#"{"human_readable":"4.23","variant":"i3","major":4}"#;
                let mut resp = Vec::new();
                resp.extend_from_slice(b"i3-ipc");
                resp.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                resp.extend_from_slice(&7u32.to_le_bytes());
                resp.extend_from_slice(payload);
                let _ = s.write_all(&resp);
            }
        }
    });
    assert!(!probe_sway_virtual_output_ipc_socket(&i3_sock));
    i3_srv.join().unwrap();

    // 4) Niri IPC socket -> MUST strictly return false (niri 26.04 does not support virtual outputs)
    let niri_sock = dir.path().join("niri.sock");
    assert!(!probe_niri_virtual_output_ipc_socket(&niri_sock));

    // 5) Read-only access(W_OK) check on temp file (never touches real /dev/uinput)
    let writable_file = dir.path().join("writable_dummy");
    fs::write(&writable_file, b"").unwrap();
    let c_writable = CString::new(writable_file.to_str().unwrap()).unwrap();
    assert!(probe_uinput_writable_at(&c_writable));
    let missing_file = dir.path().join("nonexistent_dummy");
    let c_missing = CString::new(missing_file.to_str().unwrap()).unwrap();
    assert!(!probe_uinput_writable_at(&c_missing));
}

#[test]
fn host_read_only_capability_probe_matches_ambient_wayland_session() {
    // Pure read-only probe: zero input injection, zero virtual device creation.
    let Some(wl_display) = std::env::var_os("WAYLAND_DISPLAY").filter(|v| !v.is_empty()) else {
        return;
    };
    let wl_path = std::path::PathBuf::from(&wl_display);
    let wl_socket_exists = if wl_path.is_absolute() {
        wl_path.exists()
    } else {
        std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(|dir| std::path::PathBuf::from(dir).join(&wl_display).exists())
            .unwrap_or(false)
    };
    let caps = probe_host_capabilities();
    let dp = &caps.desktop_portal;
    assert_eq!(
        dp.supports_host_input_capture(),
        dp.evdev_input_capture,
        "supports_host_input_capture() must reflect read-only /dev/input evdev availability"
    );
    if !wl_socket_exists {
        return;
    }
    eprintln!(
        "[read-only host probe] wayland_virtual_pointer={} wayland_virtual_keyboard={} uinput_writable={} evdev_input_capture={} remote_desktop={} screencast_virtual={} compositor_vdisp_ipc={} supports_virtual_display={}",
        dp.wayland_virtual_pointer,
        dp.wayland_virtual_keyboard,
        dp.uinput_writable,
        dp.evdev_input_capture,
        dp.remote_desktop_control,
        dp.screencast_virtual_source,
        dp.compositor_virtual_output_ipc,
        dp.supports_virtual_display(),
    );

    if std::env::var_os("NIRI_SOCKET").is_some_and(|v| !v.is_empty()) {
        assert!(
            dp.wayland_virtual_pointer,
            "niri host should advertise zwlr_virtual_pointer_manager_v1"
        );
        assert!(
            dp.wayland_virtual_keyboard,
            "niri host should advertise zwp_virtual_keyboard_manager_v1"
        );
        assert!(
            dp.supports_desktop_input_injection(),
            "niri host must probe desktop input injection as true"
        );
        assert_eq!(
            dp.supports_host_input_capture(),
            dp.evdev_input_capture,
            "supports_host_input_capture() must reflect read-only /dev/input evdev availability"
        );
        assert!(
            !dp.supports_virtual_display(),
            "niri 26.04 does not support standard dynamic virtual outputs; MUST probe false"
        );
    }
}

// =============================================================================
// 2. In-memory Wayland virtual pointer + virtual keyboard roundtrip test
// =============================================================================

#[derive(Debug, Default)]
struct RecordedWaylandInputOps {
    created_default_ptr_id: Option<u32>,
    created_output_ptr_id: Option<u32>,
    created_vkbd_id: Option<u32>,
    keymap_text: Option<String>,
    motion_abs: Vec<(u32, u32, u32, u32, u32)>,
    buttons: Vec<(u32, u32, u32)>,
    axis_sources: Vec<u32>,
    axis_events: Vec<(u32, f64, Option<i32>)>,
    frames: usize,
    keys: Vec<(u32, u32)>,
    modifiers: Vec<(u32, u32, u32, u32)>,
}

fn recv_wl_chunk_with_fds(
    stream: &UnixStream,
    out_bytes: &mut Vec<u8>,
    out_fds: &mut Vec<OwnedFd>,
) -> bool {
    let mut tmp = [0u8; 4096];
    let mut cmsg_space = [0u64; 32];
    let mut iov = libc::iovec {
        iov_base: tmp.as_mut_ptr().cast(),
        iov_len: tmp.len(),
    };
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &raw mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = cmsg_space.as_mut_ptr().cast();
    hdr.msg_controllen = std::mem::size_of_val(&cmsg_space);

    let rc = unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut hdr, libc::MSG_CMSG_CLOEXEC) };
    if rc <= 0 {
        return false;
    }
    out_bytes.extend_from_slice(&tmp[..rc as usize]);

    unsafe {
        let base_len = libc::CMSG_LEN(0) as usize;
        let mut cmsg = libc::CMSG_FIRSTHDR(&hdr);
        while !cmsg.is_null() {
            let r = &*cmsg;
            if r.cmsg_level == libc::SOL_SOCKET
                && r.cmsg_type == libc::SCM_RIGHTS
                && r.cmsg_len >= base_len
            {
                let count = (r.cmsg_len - base_len) / std::mem::size_of::<RawFd>();
                let ptr = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for i in 0..count {
                    let raw = std::ptr::read_unaligned(ptr.add(i));
                    if raw >= 0 {
                        out_fds.push(OwnedFd::from_raw_fd(raw));
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&hdr, cmsg);
        }
    }
    true
}

fn read_wl_u32(slice: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes(slice[off..off + 4].try_into().unwrap())
}

fn read_wl_i32(slice: &[u8], off: usize) -> i32 {
    i32::from_ne_bytes(slice[off..off + 4].try_into().unwrap())
}

fn read_wl_fixed(slice: &[u8], off: usize) -> f64 {
    f64::from(read_wl_i32(slice, off)) / 256.0
}

#[test]
fn wayland_virtual_input_in_memory_roundtrip_pointer_keyboard_and_anti_stuck_release() {
    let (client_sock, mut server_sock) = UnixStream::pair().expect("UnixStream::pair");
    let _ = server_sock.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = server_sock.set_write_timeout(Some(Duration::from_secs(3)));

    let recorded = Arc::new(Mutex::new(RecordedWaylandInputOps::default()));
    let rec_srv = Arc::clone(&recorded);

    let server_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut fds = Vec::<OwnedFd>::new();
        let mut registry_id = 0u32;
        let mut ptr_mgr_id = 0u32;
        let mut kbd_mgr_id = 0u32;

        loop {
            if !recv_wl_chunk_with_fds(&server_sock, &mut buf, &mut fds) {
                break;
            }
            let mut cursor = 0usize;
            let mut reply = Vec::new();
            while buf.len() - cursor >= 8 {
                let obj = read_wl_u32(&buf, cursor);
                let word = read_wl_u32(&buf, cursor + 4);
                let op = (word & 0xffff) as u16;
                let sz = (word >> 16) as usize;
                if sz < 8 || buf.len() - cursor < sz {
                    break;
                }
                let body = &buf[cursor + 8..cursor + sz];
                cursor += sz;

                if obj == 1 {
                    match op {
                        // wl_display::sync(callback)
                        0 => {
                            let cb_id = read_wl_u32(body, 0);
                            encode_wl_message(&mut reply, cb_id, 0, &0u32.to_ne_bytes());
                            // wl_display::delete_id(cb_id)
                            encode_wl_message(&mut reply, 1, 1, &cb_id.to_ne_bytes());
                        }
                        // wl_display::get_registry(registry)
                        1 => {
                            registry_id = read_wl_u32(body, 0);
                            for (name, iface, ver) in [
                                (1u32, "wl_seat", 5u32),
                                (2u32, "wl_output", 4u32),
                                (3u32, "zwlr_virtual_pointer_manager_v1", 2u32),
                                (4u32, "zwp_virtual_keyboard_manager_v1", 1u32),
                            ] {
                                let mut g = Vec::new();
                                g.extend_from_slice(&name.to_ne_bytes());
                                encode_wl_string(&mut g, iface);
                                g.extend_from_slice(&ver.to_ne_bytes());
                                encode_wl_message(&mut reply, registry_id, 0, &g);
                            }
                        }
                        _ => {}
                    }
                } else if obj == registry_id && op == 0 {
                    // wl_registry::bind(name, iface_str, version, new_id)
                    let name = read_wl_u32(body, 0);
                    let str_len = read_wl_u32(body, 4) as usize;
                    let padded = (str_len + 3) & !3;
                    let new_id = read_wl_u32(body, 8 + padded + 4);
                    match name {
                        2 => {
                            let output_id = new_id;
                            // Send wl_output::name("DP-2") [op=4], mode(Current, 2560, 1440, 60000) [op=1], done [op=2]
                            let mut n_body = Vec::new();
                            encode_wl_string(&mut n_body, "DP-2");
                            encode_wl_message(&mut reply, output_id, 4, &n_body);
                            let mut m_body = Vec::new();
                            m_body.extend_from_slice(&1u32.to_ne_bytes());
                            m_body.extend_from_slice(&2560i32.to_ne_bytes());
                            m_body.extend_from_slice(&1440i32.to_ne_bytes());
                            m_body.extend_from_slice(&60000i32.to_ne_bytes());
                            encode_wl_message(&mut reply, output_id, 1, &m_body);
                            encode_wl_message(&mut reply, output_id, 2, &[]);
                        }
                        3 => ptr_mgr_id = new_id,
                        4 => kbd_mgr_id = new_id,
                        _ => {}
                    }
                } else if obj == ptr_mgr_id {
                    let mut guard = rec_srv.lock().unwrap();
                    match op {
                        // create_virtual_pointer(seat, id)
                        0 => guard.created_default_ptr_id = Some(read_wl_u32(body, 4)),
                        // create_virtual_pointer_with_output(seat, output, id)
                        2 => guard.created_output_ptr_id = Some(read_wl_u32(body, 8)),
                        _ => {}
                    }
                } else if obj == kbd_mgr_id && op == 0 {
                    // create_virtual_keyboard(seat, id)
                    rec_srv.lock().unwrap().created_vkbd_id = Some(read_wl_u32(body, 4));
                } else {
                    let mut guard = rec_srv.lock().unwrap();
                    if guard.created_default_ptr_id == Some(obj)
                        || guard.created_output_ptr_id == Some(obj)
                    {
                        match op {
                            // motion_absolute(time, x, y, x_extent, y_extent)
                            1 => guard.motion_abs.push((
                                obj,
                                read_wl_u32(body, 4),
                                read_wl_u32(body, 8),
                                read_wl_u32(body, 12),
                                read_wl_u32(body, 16),
                            )),
                            // button(time, button, state)
                            2 => guard.buttons.push((
                                obj,
                                read_wl_u32(body, 4),
                                read_wl_u32(body, 8),
                            )),
                            // axis(time, axis, value)
                            3 => guard.axis_events.push((
                                read_wl_u32(body, 4),
                                read_wl_fixed(body, 8),
                                None,
                            )),
                            // frame()
                            4 => guard.frames += 1,
                            // axis_source(source)
                            5 => guard.axis_sources.push(read_wl_u32(body, 0)),
                            // axis_discrete(time, axis, value, discrete)
                            7 => guard.axis_events.push((
                                read_wl_u32(body, 4),
                                read_wl_fixed(body, 8),
                                Some(read_wl_i32(body, 12)),
                            )),
                            _ => {}
                        }
                    } else if guard.created_vkbd_id == Some(obj) {
                        match op {
                            // keymap(format, size) + 1 FD
                            0 => {
                                let size = read_wl_u32(body, 4) as usize;
                                if !fds.is_empty() {
                                    let fd = fds.remove(0);
                                    let mut file = fs::File::from(fd);
                                    let mut text = vec![0u8; size];
                                    if file.read_exact(&mut text).is_ok() {
                                        if text.last() == Some(&0) {
                                            text.pop();
                                        }
                                        guard.keymap_text =
                                            Some(String::from_utf8_lossy(&text).into_owned());
                                    }
                                }
                            }
                            // key(time, key, state)
                            1 => guard
                                .keys
                                .push((read_wl_u32(body, 4), read_wl_u32(body, 8))),
                            // modifiers(depressed, latched, locked, group)
                            2 => guard.modifiers.push((
                                read_wl_u32(body, 0),
                                read_wl_u32(body, 4),
                                read_wl_u32(body, 8),
                                read_wl_u32(body, 12),
                            )),
                            _ => {}
                        }
                    }
                }
            }
            if cursor > 0 {
                buf.drain(0..cursor);
            }
            if !reply.is_empty() && server_sock.write_all(&reply).is_err() {
                break;
            }
        }
    });

    {
        let mut backend =
            WaylandVirtualInputBackend::from_socket(client_sock).expect("connect to mock Wayland");
        assert_eq!(backend.tier(), DesktopInputTier::WaylandVirtualInput);

        // 1) Absolute motion bound to v2 wl_output "DP-2"
        backend.motion_absolute("DP-2", 0.5, 0.25).unwrap();
        // 2) Left mouse button press (left held on purpose to verify release_all!)
        backend.pointer_button(BTN_LEFT, true).unwrap();
        // 3) Scroll: dx=+1.0 (right), dy=+2.0 (PICO UP -> Wayland vertical MUST be negative!)
        backend.pointer_scroll(1.0, 2.0).unwrap();
        // 4) Keyboard Shift + A pressed (held on purpose to verify anti-stuck release!)
        backend.key(KEY_LEFTSHIFT, true).unwrap();
        backend.key(KEY_A, true).unwrap();
        // 5) Trigger anti-stuck-key cleanup
        backend.release_all().unwrap();
    }

    server_thread.join().unwrap();

    let rec = recorded.lock().unwrap();
    assert!(
        rec.created_output_ptr_id.is_some(),
        "v2 manager must create output-bound pointer"
    );
    let out_ptr = rec.created_output_ptr_id.unwrap();
    assert!(
        rec.motion_abs
            .iter()
            .any(|&(obj, x, y, ex, ey)| obj == out_ptr
                && (x as i32 - 32768).abs() <= 1
                && (y as i32 - 16384).abs() <= 1
                && ex == 65535
                && ey == 65535),
        "unexpected motion_abs events: {:?}",
        rec.motion_abs
    );

    // Button press + automatic release on release_all()
    assert!(rec.buttons.contains(&(out_ptr, BTN_LEFT, 1)));
    assert!(rec.buttons.contains(&(out_ptr, BTN_LEFT, 0)));

    // Scroll axis_source(Wheel=0), vertical negated (-30.0, discrete=-2), horizontal (+15.0, discrete=+1)
    assert!(rec.axis_sources.contains(&0));
    assert!(
        rec.axis_events
            .iter()
            .any(|&(axis, val, disc)| axis == 0 && (val + 30.0).abs() < 0.2 && disc == Some(-2)),
        "expected vertical scroll down=-30.0, got {:?}",
        rec.axis_events
    );
    assert!(
        rec.axis_events
            .iter()
            .any(|&(axis, val, disc)| axis == 1 && (val - 15.0).abs() < 0.2 && disc == Some(1)),
        "expected horizontal scroll=+15.0, got {:?}",
        rec.axis_events
    );
    assert!(rec.frames >= 4);

    // XKB keymap memfd verified
    let km = rec
        .keymap_text
        .as_deref()
        .expect("server must receive XKB keymap over memfd");
    assert!(km.starts_with("xkb_keymap {"));
    assert!(km.contains("<AC01> = 38;"));
    assert!(km.contains("modifier_map Shift"));

    // Keyboard presses, modifier update, and automatic release_all cleanup
    assert!(rec.keys.contains(&(u32::from(KEY_LEFTSHIFT), 1)));
    assert!(rec.keys.contains(&(u32::from(KEY_A), 1)));
    assert!(rec.keys.contains(&(u32::from(KEY_A), 0)));
    assert!(rec.keys.contains(&(u32::from(KEY_LEFTSHIFT), 0)));
    assert!(rec.modifiers.contains(&(XKB_MOD_SHIFT, 0, 0, 0)));
    assert!(rec.modifiers.contains(&(0, 0, 0, 0)));
}

// =============================================================================
// 3. In-memory `reis::eis` <-> `EiInputClient` protocol negotiation & injection test
// =============================================================================

#[derive(Debug, Default)]
struct RecordedEisOps {
    start_emulating_count: usize,
    stop_emulating_count: usize,
    motion_abs: Vec<(f32, f32)>,
    buttons: Vec<(u32, eis::button::ButtonState)>,
    scroll_discretes: Vec<(i32, i32)>,
    keys: Vec<(u32, eis::keyboard::KeyState)>,
    frames: usize,
}

#[test]
fn eis_in_memory_roundtrip_handshake_bind_inject_and_release_all() {
    let (client_sock, server_sock) = UnixStream::pair().expect("UnixStream::pair");
    let recorded = Arc::new(Mutex::new(RecordedEisOps::default()));
    let rec_srv = Arc::clone(&recorded);

    let srv_thread = thread::spawn(move || {
        let ctx = eis::Context::new(server_sock).expect("eis::Context::new");
        let mut handshaker = EisHandshaker::new(&ctx, 1);
        let mut resp = None;
        let deadline = Instant::now() + Duration::from_secs(3);

        while resp.is_none() && Instant::now() < deadline {
            match ctx.read() {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => return,
            }
            while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                if let Ok(Some(r)) = handshaker.handle_request(req) {
                    resp = Some(r);
                    break;
                }
            }
        }
        let Some(resp) = resp else {
            return;
        };

        // Advertise a seat with PointerAbsolute + Pointer + Button + Scroll + Keyboard
        let seat = resp.connection.seat(1);
        seat.name("pico-test-seat");
        seat.capability(1 << 0, "ei_pointer");
        seat.capability(1 << 1, "ei_pointer_absolute");
        seat.capability(1 << 2, "ei_button");
        seat.capability(1 << 3, "ei_scroll");
        seat.capability(1 << 4, "ei_keyboard");
        seat.done();
        let _ = ctx.flush();

        let mut device_sent = false;
        let mut serial = 2u32;
        let mut _held_objects: Vec<Box<dyn std::any::Any>> = Vec::new();

        while Instant::now() < deadline {
            match ctx.read() {
                Ok(0) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            }
            while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                match req {
                    eis::Request::Seat(_, eis::seat::Request::Bind { .. }) if !device_sent => {
                        device_sent = true;
                        let dev = seat.device(1);
                        dev.name("pico-virtual-combo");
                        dev.device_type(eis::device::DeviceType::Virtual);
                        dev.region_mapping_id("pico_phys_0");
                        dev.region(0, 0, 2560, 1440, 1.0);
                        let p_rel: eis::Pointer = dev.interface(1);
                        let p_abs: eis::PointerAbsolute = dev.interface(1);
                        let btn: eis::Button = dev.interface(1);
                        let scroll: eis::Scroll = dev.interface(1);
                        let kbd: eis::Keyboard = dev.interface(1);
                        dev.done();
                        dev.resumed(serial);
                        serial += 1;
                        let _ = ctx.flush();
                        _held_objects.push(Box::new((dev, p_rel, p_abs, btn, scroll, kbd)));
                    }
                    eis::Request::Device(_, eis::device::Request::StartEmulating { .. }) => {
                        rec_srv.lock().unwrap().start_emulating_count += 1;
                    }
                    eis::Request::Device(_, eis::device::Request::StopEmulating { .. }) => {
                        rec_srv.lock().unwrap().stop_emulating_count += 1;
                    }
                    eis::Request::Device(_, eis::device::Request::Frame { .. }) => {
                        rec_srv.lock().unwrap().frames += 1;
                    }
                    eis::Request::PointerAbsolute(
                        _,
                        eis::pointer_absolute::Request::MotionAbsolute { x, y },
                    ) => {
                        rec_srv.lock().unwrap().motion_abs.push((x, y));
                    }
                    eis::Request::Button(_, eis::button::Request::Button { button, state }) => {
                        rec_srv.lock().unwrap().buttons.push((button, state));
                    }
                    eis::Request::Scroll(_, eis::scroll::Request::ScrollDiscrete { x, y }) => {
                        rec_srv.lock().unwrap().scroll_discretes.push((x, y));
                    }
                    eis::Request::Keyboard(_, eis::keyboard::Request::Key { key, state }) => {
                        rec_srv.lock().unwrap().keys.push((key, state));
                    }
                    _ => {}
                }
            }
        }
    });

    {
        let mut client =
            EiInputClient::from_stream(client_sock, "pico-test-client").expect("EIS client setup");
        assert_eq!(client.tier(), DesktopInputTier::PortalRemoteDesktopEis);

        client.motion_absolute("pico_phys_0", 0.5, 0.5).unwrap();
        client.pointer_button(BTN_LEFT, true).unwrap();
        client.pointer_scroll(0.0, 1.0).unwrap();
        client.key(KEY_A, true).unwrap();
        // Release stuck button & key automatically
        client.release_all().unwrap();
    }

    srv_thread.join().unwrap();

    let rec = recorded.lock().unwrap();
    assert!(rec.start_emulating_count >= 1);
    assert!(rec.stop_emulating_count >= 1);
    assert!(
        rec.motion_abs
            .iter()
            .any(|&(x, y)| (x - 1280.0).abs() < 1.0 && (y - 720.0).abs() < 1.0),
        "unexpected EIS motion_abs: {:?}",
        rec.motion_abs
    );
    assert!(
        rec.buttons
            .contains(&(BTN_LEFT, eis::button::ButtonState::Press))
    );
    assert!(
        rec.buttons
            .contains(&(BTN_LEFT, eis::button::ButtonState::Released))
    );
    assert!(
        rec.scroll_discretes.contains(&(0, -120)),
        "expected EIS scroll_discrete (0, -120), got {:?}",
        rec.scroll_discretes
    );
    assert!(
        rec.keys
            .contains(&(u32::from(KEY_A), eis::keyboard::KeyState::Press))
    );
    assert!(
        rec.keys
            .contains(&(u32::from(KEY_A), eis::keyboard::KeyState::Released))
    );
    assert!(rec.frames >= 5);
}

// =============================================================================
// 4. Multi-monitor coordinate mapping, modifiers, XKB keymap, and uinput ABI layout
// =============================================================================

#[test]
fn multimonitor_coord_mapping_modifier_state_and_uinput_abi_layout() {
    let displays = vec![
        DisplayTargetGeometry {
            display_id: "pico_phys_0".to_owned(),
            connector_name: "DP-1".to_owned(),
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        },
        DisplayTargetGeometry {
            display_id: "pico_phys_1".to_owned(),
            connector_name: "DP-2".to_owned(),
            origin_x: 1920,
            origin_y: 0,
            width: 1920,
            height: 1080,
        },
    ];

    // Center of left monitor -> x = 0.25 of combined width, y = 0.5
    let (gx0, gy0) = map_display_norm_to_bounding_box(&displays, "pico_phys_0", 0.5, 0.5);
    assert!((gx0 - 0.25).abs() < 1e-4);
    assert!((gy0 - 0.5).abs() < 1e-4);

    // Center of right monitor (matched by connector name) -> x = 0.75, y = 0.5
    let (gx1, gy1) = map_display_norm_to_bounding_box(&displays, "DP-2", 0.5, 0.5);
    assert!((gx1 - 0.75).abs() < 1e-4);
    assert!((gy1 - 0.5).abs() < 1e-4);

    // Out-of-range & NaN clamping
    assert_eq!(map_norm_to_u32_extent(-0.5, 65535), 0);
    assert_eq!(map_norm_to_u32_extent(1.8, 65535), 65535);
    assert_eq!(map_norm_to_u32_extent(f32::NAN, 65535), 0);

    // Modifier state machine
    let mut pressed = PressedInputState::default();
    assert_eq!(
        pressed.record_key(KEY_LEFTSHIFT, true).depressed,
        XKB_MOD_SHIFT
    );
    assert_eq!(
        pressed.record_key(KEY_LEFTCTRL, true).depressed,
        XKB_MOD_SHIFT | XKB_MOD_CONTROL
    );
    assert_eq!(
        pressed.record_key(KEY_LEFTALT, true).depressed,
        XKB_MOD_SHIFT | XKB_MOD_CONTROL | XKB_MOD_MOD1
    );
    assert_eq!(
        pressed.record_key(KEY_LEFTMETA, true).depressed,
        XKB_MOD_SHIFT | XKB_MOD_CONTROL | XKB_MOD_MOD1 | XKB_MOD_MOD4
    );
    assert_eq!(pressed.record_key(KEY_CAPSLOCK, true).locked, XKB_MOD_LOCK);
    assert_eq!(pressed.record_key(KEY_CAPSLOCK, false).locked, XKB_MOD_LOCK);
    assert_eq!(
        pressed.record_key(KEY_NUMLOCK, true).locked,
        XKB_MOD_LOCK | XKB_MOD_MOD2
    );
    let (btns, keys) = pressed.take_all_pressed();
    assert!(btns.is_empty());
    assert_eq!(keys.len(), 5);
    assert_eq!(pressed.modifier_state().depressed, 0);

    // Standard XKB keymap sanity check
    let keymap = standard_us_evdev_xkb_keymap();
    assert!(keymap.contains("xkb_keycodes"));
    assert!(keymap.contains("xkb_types"));
    assert!(keymap.contains("xkb_compatibility"));
    assert!(keymap.contains("xkb_symbols"));

    // Linux <linux/uinput.h> exact ABI struct sizes and ioctl numbers (read-only compile-time check)
    assert_eq!(std::mem::size_of::<UinputSetup>(), 92);
    assert_eq!(std::mem::size_of::<UinputAbsSetup>(), 28);
    assert_eq!(UI_DEV_SETUP, 0x405c_5503);
    assert_eq!(UI_ABS_SETUP, 0x401c_5504);
}

// =============================================================================
// 5. DaemonCore E2E input routing, switch gating, anti-stuck release & cursor style dedup
// =============================================================================

#[derive(Clone, Debug, PartialEq)]
enum MockInputEvent {
    Displays(usize),
    MotionAbs(String, i32, i32),
    MotionRel(i32, i32),
    Button(u32, bool),
    Scroll(i32, i32),
    Key(u16, bool),
    ReleaseAll,
}

struct RecordingInputBackend {
    log: Arc<Mutex<Vec<MockInputEvent>>>,
}

impl DesktopInputBackend for RecordingInputBackend {
    fn tier(&self) -> DesktopInputTier {
        DesktopInputTier::Custom
    }
    fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
        self.log
            .lock()
            .unwrap()
            .push(MockInputEvent::Displays(displays.len()));
    }
    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        self.log.lock().unwrap().push(MockInputEvent::MotionAbs(
            display_id.to_owned(),
            (norm_x * 1000.0).round() as i32,
            (norm_y * 1000.0).round() as i32,
        ));
        Ok(())
    }
    fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        self.log.lock().unwrap().push(MockInputEvent::MotionRel(
            dx.round() as i32,
            dy.round() as i32,
        ));
        Ok(())
    }
    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        self.log
            .lock()
            .unwrap()
            .push(MockInputEvent::Button(evdev_button, pressed));
        Ok(())
    }
    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        self.log
            .lock()
            .unwrap()
            .push(MockInputEvent::Scroll(dx.round() as i32, dy.round() as i32));
        Ok(())
    }
    fn key(&mut self, evdev_key: u16, pressed: bool) -> Result<(), String> {
        self.log
            .lock()
            .unwrap()
            .push(MockInputEvent::Key(evdev_key, pressed));
        Ok(())
    }
    fn release_all(&mut self) -> Result<(), String> {
        self.log.lock().unwrap().push(MockInputEvent::ReleaseAll);
        Ok(())
    }
}

fn wait_for_log_condition<F>(log: &Arc<Mutex<Vec<MockInputEvent>>>, pred: F)
where
    F: Fn(&[MockInputEvent]) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if pred(&log.lock().unwrap()) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for mock input backend events: {:?}",
        log.lock().unwrap()
    );
}

#[tokio::test]
async fn daemon_core_routes_desktop_input_gates_switch_releases_stuck_keys_and_dedups_cursor_style()
{
    let shm_writer = Arc::new(TrackingShmWriter::create("stage-a-daemon-core-test").unwrap());
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));

    let log = Arc::new(Mutex::new(Vec::<MockInputEvent>::new()));
    core.set_desktop_input_injector(DesktopInputInjector::with_backend(Box::new(
        RecordingInputBackend {
            log: Arc::clone(&log),
        },
    )));

    // Attach loopback TCP transport so we can inspect real Ch1 MouseCursorStyleEvent wire frames
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (mut peer_tcp, (agent_tcp, peer_addr)) =
        tokio::try_join!(tokio::net::TcpStream::connect(addr), listener.accept(),).unwrap();
    let (inbound_tx, _inbound_rx) = mpsc::channel(64);
    let conn_id = core.allocate_conn_id();
    core.attach_new_transport(attach_tcp_stream(
        conn_id,
        agent_tcp,
        peer_addr,
        generate_prc1_token(),
        false,
        Duration::from_secs(60),
        inbound_tx,
    ));
    core.channel_table.register_switch_control(1, &[2]).unwrap();

    // Enter Authorized session with deterministic numeric physical display
    let grant = core.media_gate.grant();
    let session_gen = grant.generation();
    let phys_display = PhysicalDisplayInfo::headless_fallback();
    let phys_id = phys_display.display_id.clone();
    assert!(
        phys_id.len() <= 9 && phys_id.parse::<u64>().is_ok_and(|id| id > 0),
        "physical display_id must be a non-zero <=9-digit decimal string: {phys_id}"
    );
    let mut session = AuthorizedSession::new(
        "PICO Test HMD".to_owned(),
        "127.0.0.1".to_owned(),
        grant,
        Arc::clone(&shm_writer),
    )
    .with_physical_displays(vec![phys_display]);
    session.video_streaming_active = true;
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    // Helper to inject inbound Ch1 auth frame into DaemonCore
    let send_inbound_ch1 = |core: &mut DaemonCore, ev: AuthCh1Event| {
        let raw = encode_ch1_mux_frame(1, &Ch1EventEnvelope::Auth(ev)).unwrap();
        let mut buf = BytesMut::from(raw.as_ref());
        let frame = try_decode_mux_frame(&mut buf).unwrap().unwrap();
        core.handle_transport_event(TransportInboundEvent::Frame { conn_id, frame });
    };

    // 1) MotionEvent: hover, down, up, vertical & horizontal scroll
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 100,
            display_id: phys_id.clone(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_HOVER_MOVE,
            norm_x: 0.4,
            norm_y: 0.6,
            axis_type: 0,
            axis_value: 0,
        }),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 110,
            display_id: phys_id.clone(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_DOWN,
            norm_x: 0.4,
            norm_y: 0.6,
            axis_type: 0,
            axis_value: 0,
        }),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 120,
            display_id: phys_id.clone(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_UP,
            norm_x: 0.4,
            norm_y: 0.6,
            axis_type: 0,
            axis_value: 0,
        }),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 130,
            display_id: phys_id.clone(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_SCROLL,
            norm_x: 0.4,
            norm_y: 0.6,
            axis_type: MOTION_AXIS_VSCROLL,
            axis_value: 3,
        }),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 135,
            display_id: phys_id.clone(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_SCROLL,
            norm_x: 0.4,
            norm_y: 0.6,
            axis_type: MOTION_AXIS_HSCROLL,
            axis_value: -2,
        }),
    );

    // 2) XRShellInputButtonEvent: display region enter (99, active=true) / leave (99, active=false)
    //    must NOT inject BTN_LEFT, and leaving triggers ReleaseAll.
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 140,
            source_type: XR_SHELL_SOURCE_DISPLAY_REGION,
            button_id: 0,
            active: true,
        }),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 150,
            source_type: XR_SHELL_SOURCE_DISPLAY_REGION,
            button_id: 0,
            active: false,
        }),
    );

    // 3) InputDeviceEvent: Windows VK 'A' (0x41 -> KEY_A), Android ENTER (66 -> KEY_ENTER), right mouse click
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::InputDevice(InputDeviceEvent::keyboard_event(
            InputDeviceType::KeyboardWindows,
            0x41,
            true,
        )),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::InputDevice(InputDeviceEvent::keyboard_event(
            InputDeviceType::KeyboardAndroid,
            66,
            true,
        )),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::InputDevice(InputDeviceEvent::mouse_button(2, true)),
    );

    wait_for_log_condition(&log, |events| {
        events.contains(&MockInputEvent::MotionAbs(phys_id.clone(), 400, 600))
            && events.contains(&MockInputEvent::Scroll(0, 3))
            && events.contains(&MockInputEvent::Scroll(-2, 0))
            && events.contains(&MockInputEvent::Key(KEY_A, true))
            && events.contains(&MockInputEvent::Key(KEY_ENTER, true))
            && events.contains(&MockInputEvent::Button(BTN_RIGHT, true))
    });

    // 4) Engage PCH State B -> must immediately trigger ReleaseAll to clear pre-PCH presses,
    //    AND under official S09 unified 3D cursor reflection, 90Hz headset MotionEvent / reflected
    //    InputDeviceEvent pass directly through to desktop_input without exiting PCH!
    struct ReadyDummyCapture;
    impl pico_agent::host_input_capture::CustomHostCaptureBackend for ReadyDummyCapture {}
    let (cap_tx, cap_rx) = std::sync::mpsc::channel();
    let capture = pico_agent::host_input_capture::HostInputCapture::spawn_custom(
        Box::new(ReadyDummyCapture),
        Arc::new(cap_tx),
    )
    .unwrap();
    core.set_host_input_capture(Some(capture));
    if let Ok(ready_ev) = cap_rx.recv_timeout(Duration::from_secs(1)) {
        core.handle_host_input_capture_event(ready_ev);
    }

    let release_count_before = log
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, MockInputEvent::ReleaseAll))
        .count();
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::PchActive(pico_protocol::messages::PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    wait_for_log_condition(&log, |events| {
        events
            .iter()
            .filter(|e| matches!(e, MockInputEvent::ReleaseAll))
            .count()
            > release_count_before
    });
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 200,
            display_id: phys_id.clone(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_DOWN,
            norm_x: 0.5,
            norm_y: 0.5,
            axis_type: 0,
            axis_value: 0,
        }),
    );
    send_inbound_ch1(
        &mut core,
        AuthCh1Event::InputDevice(InputDeviceEvent::keyboard_uinput(KEY_A, false)),
    );
    wait_for_log_condition(&log, |events| {
        events.contains(&MockInputEvent::MotionAbs(phys_id.clone(), 500, 500))
            && events.contains(&MockInputEvent::Button(BTN_LEFT, true))
            && events.contains(&MockInputEvent::Key(KEY_A, false))
    });
    assert!(
        core.is_pch_control_engaged(),
        "90Hz reflected MotionEvent/InputDeviceEvent during State B must NOT exit PCH"
    );

    // 5) MouseCursorStyleEvent deduplication: Default -> Default (dup) -> Text -> Text (dup) -> Hand -> Unknown
    for style in [
        MouseCursorStyle::Default,
        MouseCursorStyle::Default,
        MouseCursorStyle::Text,
        MouseCursorStyle::Text,
        MouseCursorStyle::Hand,
        MouseCursorStyle::Unknown,
    ] {
        core.handle_desktop_cursor_style(DesktopCursorStyleUpdate {
            session_gen,
            display_id: phys_id.clone(),
            style,
        });
    }

    use tokio::io::AsyncReadExt as _;
    let mut emitted_styles = Vec::new();
    let mut wire_buf = BytesMut::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while emitted_styles.len() < 4 && Instant::now() < deadline {
        let mut tmp = [0u8; 512];
        if let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(100), peer_tcp.read(&mut tmp)).await
            && n > 0
        {
            wire_buf.extend_from_slice(&tmp[..n]);
            while let Ok(Some(mux)) = try_decode_mux_frame(&mut wire_buf) {
                if mux.channel == 1
                    && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::MouseCursorStyle(ev))) =
                        decode_ch1_event(&mux.payload)
                {
                    emitted_styles.push(ev.cursor_style);
                }
            }
        }
    }
    assert_eq!(
        emitted_styles,
        vec![
            MouseCursorStyle::Default.as_i32(),
            MouseCursorStyle::Text.as_i32(),
            MouseCursorStyle::Hand.as_i32(),
            MouseCursorStyle::Unknown.as_i32(),
        ]
    );

    // 6) Stopping wireless streaming must trigger another ReleaseAll
    let prev_releases = log
        .lock()
        .unwrap()
        .iter()
        .filter(|e| **e == MockInputEvent::ReleaseAll)
        .count();
    core.stop_all_wireless_streaming();
    wait_for_log_condition(&log, |events| {
        events
            .iter()
            .filter(|e| **e == MockInputEvent::ReleaseAll)
            .count()
            > prev_releases
    });
}

// =============================================================================
// 6. XCursor binary parser, pixel normalization, real theme read-only check & geometry fallback
// =============================================================================

fn make_solid_rect_rgba(
    w: u32,
    h: u32,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    rgba: [u8; 4],
) -> Vec<u8> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    for y in y0..=y1.min(h - 1) {
        for x in x0..=x1.min(w - 1) {
            let off = ((y * w + x) * 4) as usize;
            px[off..off + 4].copy_from_slice(&rgba);
        }
    }
    px
}

#[test]
fn xcursor_binary_parse_format_normalization_geometry_fallback_and_dedup() {
    // 1) Synthetic multi-size XCursor roundtrip (24x24 + 48x48)
    let mut bgra_24 = vec![0u8; 24 * 24 * 4];
    for y in 2..18 {
        for x in 2..(2 + (y - 1).min(12)) {
            let off = (y * 24 + x) * 4;
            bgra_24[off] = 200; // B
            bgra_24[off + 1] = 200; // G
            bgra_24[off + 2] = 200; // R
            bgra_24[off + 3] = 255; // A
        }
    }
    let mut bgra_48 = vec![0u8; 48 * 48 * 4];
    for y in 4..36 {
        for x in 4..(4 + (y - 2).min(24)) {
            let off = (y * 48 + x) * 4;
            bgra_48[off] = 200;
            bgra_48[off + 1] = 200;
            bgra_48[off + 2] = 200;
            bgra_48[off + 3] = 255;
        }
    }
    let encoded = encode_test_xcursor_bytes(&[
        XCursorImage {
            nominal_size: 24,
            width: 24,
            height: 24,
            xhot: 2,
            yhot: 2,
            delay_ms: 0,
            bgra_premul: bgra_24.clone(),
        },
        XCursorImage {
            nominal_size: 48,
            width: 48,
            height: 48,
            xhot: 4,
            yhot: 4,
            delay_ms: 0,
            bgra_premul: bgra_48.clone(),
        },
    ]);
    let parsed = parse_xcursor_bytes(&encoded).expect("parse synthetic Xcur");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].width, 24);
    assert_eq!(parsed[1].width, 48);

    // 2) Straight vs Premultiplied and BGRA vs RGBA produce identical normalized RGBA
    let semi_bgra_straight = CursorBitmapSample {
        width: 2,
        height: 1,
        stride: 8,
        hotspot_x: 0,
        hotspot_y: 0,
        format: CursorPixelFormat::BgraStraight,
        // pixel 0: B=100, G=200, R=255, A=128 -> premul RGBA: (128, 100, 50, 128); pixel 1: A=0 dirty RGB
        pixels: vec![100, 200, 255, 128, 99, 88, 77, 0],
    };
    let semi_rgba_premul = CursorBitmapSample {
        width: 2,
        height: 1,
        stride: 8,
        hotspot_x: 0,
        hotspot_y: 0,
        format: CursorPixelFormat::RgbaPremul,
        pixels: vec![128, 100, 50, 128, 0, 0, 0, 0],
    };
    assert_eq!(
        normalize_cursor_to_premul_rgba(&semi_bgra_straight),
        normalize_cursor_to_premul_rgba(&semi_rgba_premul)
    );

    // 3) Theme classifier exact + fractional scale match
    let mut clf = CursorStyleClassifier::empty();
    for img in &parsed {
        clf.register_xcursor_image(img, MouseCursorStyle::Default);
    }
    assert_eq!(
        clf.classify_observation(&CursorObservation::Bitmap(CursorBitmapSample {
            width: 24,
            height: 24,
            stride: 96,
            hotspot_x: 2,
            hotspot_y: 2,
            format: CursorPixelFormat::BgraPremul,
            pixels: bgra_24,
        })),
        MouseCursorStyle::Default
    );
    assert_eq!(
        clf.classify_observation(&CursorObservation::Hidden),
        MouseCursorStyle::Unknown
    );

    // 4) Deterministic geometric fallback classifier for custom app-drawn cursors
    let empty_px = vec![0u8; 24 * 24 * 4];
    assert_eq!(
        classify_cursor_geometry(24, 24, 0, 0, &empty_px),
        MouseCursorStyle::Unknown
    );

    // Thin vertical I-beam (top/bottom serif + thin stem)
    let mut ibeam = make_solid_rect_rgba(24, 24, 11, 2, 12, 21, [255, 255, 255, 255]);
    for x in 8..=15 {
        for y in [2usize, 21usize] {
            let off = (y * 24 + x) * 4;
            ibeam[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
    }
    assert_eq!(
        classify_cursor_geometry(24, 24, 11, 11, &ibeam),
        MouseCursorStyle::Text
    );

    // Wide horizontal bar -> ResizeHorizontal
    let hbar = make_solid_rect_rgba(24, 24, 2, 10, 21, 13, [255, 255, 255, 255]);
    assert_eq!(
        classify_cursor_geometry(24, 24, 12, 12, &hbar),
        MouseCursorStyle::ResizeHorizontal
    );

    // Crosshair (+ shape)
    let mut cross = vec![0u8; 24 * 24 * 4];
    for i in 2..=21 {
        let h_off = (12 * 24 + i) * 4;
        let v_off = (i * 24 + 12) * 4;
        cross[h_off..h_off + 4].copy_from_slice(&[255, 255, 255, 255]);
        cross[v_off..v_off + 4].copy_from_slice(&[255, 255, 255, 255]);
    }
    assert_eq!(
        classify_cursor_geometry(24, 24, 12, 12, &cross),
        MouseCursorStyle::Crosshair
    );

    // NW-SE diagonal line
    let mut nwse = vec![0u8; 24 * 24 * 4];
    for i in 3..=20 {
        let off = (i * 24 + i) * 4;
        nwse[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
    }
    assert_eq!(
        classify_cursor_geometry(24, 24, 12, 12, &nwse),
        MouseCursorStyle::ResizeDiagonalNwse
    );

    // NE-SW diagonal line
    let mut nesw = vec![0u8; 24 * 24 * 4];
    for i in 3..=20 {
        let off = (i * 24 + (23 - i)) * 4;
        nesw[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
    }
    assert_eq!(
        classify_cursor_geometry(24, 24, 12, 12, &nesw),
        MouseCursorStyle::ResizeDiagonalNesw
    );

    // Bounded cache eviction check (> 256 unique custom bitmaps)
    let mut cache_clf = CursorStyleClassifier::empty();
    for i in 0..300u32 {
        let mut px = make_solid_rect_rgba(16, 16, 1, 1, 10, 10, [255, 255, 255, 255]);
        px[0] = (i & 0xff) as u8;
        px[1] = ((i >> 8) & 0xff) as u8;
        px[3] = 255;
        let _ = cache_clf.classify_bitmap(&CursorBitmapSample {
            width: 16,
            height: 16,
            stride: 64,
            hotspot_x: 1,
            hotspot_y: 1,
            format: CursorPixelFormat::RgbaPremul,
            pixels: px,
        });
    }
    assert!(cache_clf.cache_len() <= 256);

    // 5) Deduplicator behavior
    let mut dedup = CursorStyleDeduplicator::new();
    assert_eq!(
        dedup.observe(MouseCursorStyle::Default),
        Some(MouseCursorStyle::Default)
    );
    assert_eq!(dedup.observe(MouseCursorStyle::Default), None);
    assert_eq!(
        dedup.observe(MouseCursorStyle::Text),
        Some(MouseCursorStyle::Text)
    );
    dedup.reset();
    assert_eq!(
        dedup.observe(MouseCursorStyle::Text),
        Some(MouseCursorStyle::Text)
    );
}

#[test]
fn xcursor_read_only_host_adwaita_theme_classification() {
    let adwaita_dir = Path::new("/usr/share/icons/Adwaita/cursors");
    if !adwaita_dir.is_dir() {
        return;
    }

    let mut clf = CursorStyleClassifier::empty();
    let (files, images) = clf.load_cursors_dir(adwaita_dir);
    assert!(
        files >= 8,
        "expected at least 8 standard cursors in Adwaita, got {files}"
    );
    assert!(images >= files);

    let checks = [
        ("default", MouseCursorStyle::Default),
        ("text", MouseCursorStyle::Text),
        ("crosshair", MouseCursorStyle::Crosshair),
        ("pointer", MouseCursorStyle::Hand),
        ("ew-resize", MouseCursorStyle::ResizeHorizontal),
        ("ns-resize", MouseCursorStyle::ResizeVertical),
        ("nwse-resize", MouseCursorStyle::ResizeDiagonalNwse),
        ("nesw-resize", MouseCursorStyle::ResizeDiagonalNesw),
        ("grab", MouseCursorStyle::Grab),
        ("grabbing", MouseCursorStyle::Grabbing),
        ("not-allowed", MouseCursorStyle::NotAllowed),
    ];

    for (name, expected_style) in checks {
        let path = adwaita_dir.join(name);
        if !path.exists() {
            continue;
        }
        let raw = fs::read(&path).expect("read Adwaita cursor file");
        let parsed = parse_xcursor_bytes(&raw).expect("parse Adwaita cursor file");
        assert!(!parsed.is_empty(), "Adwaita cursor {name} had no images");
        for img in parsed {
            let classified = clf.classify_bitmap(&CursorBitmapSample {
                width: img.width,
                height: img.height,
                stride: img.width * 4,
                hotspot_x: img.xhot as i32,
                hotspot_y: img.yhot as i32,
                format: CursorPixelFormat::BgraPremul,
                pixels: img.bgra_premul,
            });
            assert_eq!(
                classified, expected_style,
                "Adwaita cursor '{name}' ({}x{}) misclassified as {classified:?}",
                img.width, img.height
            );
        }
    }
}

#[test]
fn portal_cursor_mode_selection_and_meta_cursor_pod_encoding() {
    // Embedded + Metadata + Hidden (7): paint_cursors=true keeps Embedded (2); paint_cursors=false with observer uses Metadata (4)
    assert_eq!(select_portal_cursor_mode(7, true, true), 2);
    assert_eq!(select_portal_cursor_mode(7, false, true), 4);
    assert_eq!(select_portal_cursor_mode(7, false, false), 1);

    // Only Hidden + Embedded (3): never returns unsupported Metadata (4)
    assert_eq!(select_portal_cursor_mode(3, true, true), 2);
    assert_eq!(select_portal_cursor_mode(3, false, true), 1);

    // Only Metadata (4): safely selects Metadata
    assert_eq!(select_portal_cursor_mode(4, true, true), 4);

    let pod_bytes = build_pipewire_meta_cursor_param_pod().expect("serialize MetaCursor pod");
    assert!(!pod_bytes.is_empty());
}

// =============================================================================
// 8. Round 1 Review Regressions: P0-1, P1-1, P1-2, P1-3, P2-3
// =============================================================================

#[test]
fn desktop_input_wheel_detent_scaling_across_wayland_eis_uinput_and_motion_event() {
    // 1) MotionEvent scroll normalization: per Android MotionEvent specification
    //    (AXIS_VSCROLL / AXIS_HSCROLL), values are already logical wheel detents with zero guessing.
    assert!((normalize_motion_scroll_detents(1) - 1.0).abs() < 1e-6);
    assert!((normalize_motion_scroll_detents(-3) + 3.0).abs() < 1e-6);
    assert!((normalize_motion_scroll_detents(12) - 12.0).abs() < 1e-6);
    assert!((normalize_motion_scroll_detents(60) - 60.0).abs() < 1e-6);
    assert!((normalize_motion_scroll_detents(-120) + 120.0).abs() < 1e-6);

    // 3) InputDeviceEvent(keycode=101, ±100.0) -> DesktopInputInjector -> logical ±1.0 detents
    //    (and uinput REL_WHEEL = dy.round() == ±1, NOT ±100).
    struct FloatScrollBackend {
        scrolls: Arc<Mutex<Vec<(f32, f32)>>>,
    }
    impl DesktopInputBackend for FloatScrollBackend {
        fn tier(&self) -> DesktopInputTier {
            DesktopInputTier::Custom
        }
        fn update_displays(&mut self, _: &[DisplayTargetGeometry]) {}
        fn motion_absolute(&mut self, _: &str, _: f32, _: f32) -> Result<(), String> {
            Ok(())
        }
        fn motion_relative(&mut self, _: f32, _: f32) -> Result<(), String> {
            Ok(())
        }
        fn pointer_button(&mut self, _: u32, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
            self.scrolls.lock().unwrap().push((dx, dy));
            Ok(())
        }
        fn key(&mut self, _: u16, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    let scroll_log = Arc::new(Mutex::new(Vec::<(f32, f32)>::new()));
    let mut injector = DesktopInputInjector::with_backend(Box::new(FloatScrollBackend {
        scrolls: Arc::clone(&scroll_log),
    }));
    injector.handle_input_device_event(&InputDeviceEvent::mouse_scroll(100.0, 100.0));
    injector.handle_input_device_event(&InputDeviceEvent::mouse_scroll(-100.0, -100.0));
    injector.handle_motion_event(&MotionEvent {
        display_id: "DP-1".to_owned(),
        action: MOTION_ACTION_SCROLL,
        norm_x: 0.5,
        norm_y: 0.5,
        axis_type: MOTION_AXIS_VSCROLL,
        axis_value: -1,
        hmd_timestamp_ms: 0,
        source_or_tool_type: 0,
    });
    injector.handle_motion_event(&MotionEvent {
        display_id: "DP-1".to_owned(),
        action: MOTION_ACTION_SCROLL,
        norm_x: 0.5,
        norm_y: 0.5,
        axis_type: MOTION_AXIS_HSCROLL,
        axis_value: 2,
        hmd_timestamp_ms: 0,
        source_or_tool_type: 0,
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while scroll_log.lock().unwrap().len() < 4 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    injector.shutdown();

    let scrolls = scroll_log.lock().unwrap().clone();
    assert_eq!(scrolls.len(), 4);
    assert!((scrolls[0].0 - 1.0).abs() < 0.01 && (scrolls[0].1 - 1.0).abs() < 0.01);
    assert_eq!(
        scrolls[0].0.round() as i32,
        1,
        "uinput REL_HWHEEL must be 1 detent, not 100"
    );
    assert_eq!(
        scrolls[0].1.round() as i32,
        1,
        "uinput REL_WHEEL must be 1 detent, not 100"
    );
    assert!((scrolls[1].0 + 1.0).abs() < 0.01 && (scrolls[1].1 + 1.0).abs() < 0.01);
    assert!((scrolls[2].0).abs() < 0.01 && (scrolls[2].1 + 1.0).abs() < 0.01);
    assert!((scrolls[3].0 - 2.0).abs() < 0.01 && (scrolls[3].1).abs() < 0.01);

    // 4) Wayland backend with +100.0 wire -> 1.0 detent -> axis ≈ ∓15.0, discrete == ∓1 (NOT 100).
    let (wl_client, mut wl_server) = UnixStream::pair().unwrap();
    let wl_recorded = Arc::new(Mutex::new(RecordedWaylandInputOps::default()));
    let wl_rec_bg = Arc::clone(&wl_recorded);
    let wl_srv = thread::spawn(move || {
        let _ = wl_server.set_read_timeout(Some(Duration::from_millis(50)));
        let mut buf = Vec::new();
        let mut fds = Vec::new();
        let mut registry_id = 0u32;
        let mut ptr_mgr_id = 0u32;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !recv_wl_chunk_with_fds(&wl_server, &mut buf, &mut fds) {
                break;
            }
            let mut cursor = 0usize;
            let mut reply = Vec::new();
            while buf.len() - cursor >= 8 {
                let obj = read_wl_u32(&buf, cursor);
                let word = read_wl_u32(&buf, cursor + 4);
                let op = (word & 0xffff) as u16;
                let sz = (word >> 16) as usize;
                if sz < 8 || buf.len() - cursor < sz {
                    break;
                }
                let body = &buf[cursor + 8..cursor + sz];
                cursor += sz;
                if obj == 1 {
                    if op == 0 {
                        let cb = read_wl_u32(body, 0);
                        encode_wl_message(&mut reply, cb, 0, &0u32.to_ne_bytes());
                        encode_wl_message(&mut reply, 1, 1, &cb.to_ne_bytes());
                    } else if op == 1 {
                        registry_id = read_wl_u32(body, 0);
                        for (name, iface, ver) in [
                            (1u32, "wl_seat", 7u32),
                            (2, "zwlr_virtual_pointer_manager_v1", 2),
                        ] {
                            let mut g = Vec::new();
                            g.extend_from_slice(&name.to_ne_bytes());
                            encode_wl_string(&mut g, iface);
                            g.extend_from_slice(&ver.to_ne_bytes());
                            encode_wl_message(&mut reply, registry_id, 0, &g);
                        }
                    }
                } else if obj == registry_id && op == 0 {
                    let name = read_wl_u32(body, 0);
                    let slen = read_wl_u32(body, 4) as usize;
                    let padded = (slen + 3) & !3;
                    let new_id = read_wl_u32(body, 8 + padded + 4);
                    if name == 2 {
                        ptr_mgr_id = new_id;
                    }
                } else if obj == ptr_mgr_id && op == 0 {
                    wl_rec_bg.lock().unwrap().created_default_ptr_id = Some(read_wl_u32(body, 4));
                } else {
                    let mut g = wl_rec_bg.lock().unwrap();
                    if g.created_default_ptr_id == Some(obj) {
                        match op {
                            5 => g.axis_sources.push(read_wl_u32(body, 0)),
                            7 => g.axis_events.push((
                                read_wl_u32(body, 4),
                                read_wl_fixed(body, 8),
                                Some(read_wl_i32(body, 12)),
                            )),
                            _ => {}
                        }
                    }
                }
            }
            if cursor > 0 {
                buf.drain(0..cursor);
            }
            if !reply.is_empty() && wl_server.write_all(&reply).is_err() {
                break;
            }
        }
    });
    {
        let mut wl_backend = WaylandVirtualInputBackend::from_socket(wl_client).unwrap();
        // Feed converted detents from +100.0 wire wheel up/right and -100.0 wire wheel down/left.
        wl_backend
            .pointer_scroll(
                100.0 / PICO_WHEEL_UNITS_PER_DETENT,
                100.0 / PICO_WHEEL_UNITS_PER_DETENT,
            )
            .unwrap();
        wl_backend
            .pointer_scroll(
                -100.0 / PICO_WHEEL_UNITS_PER_DETENT,
                -100.0 / PICO_WHEEL_UNITS_PER_DETENT,
            )
            .unwrap();
    }
    wl_srv.join().unwrap();
    let wl_rec = wl_recorded.lock().unwrap();
    assert!(
        wl_rec
            .axis_events
            .iter()
            .any(|&(ax, val, disc)| ax == 0 && (val + 15.0).abs() < 0.2 && disc == Some(-1)),
        "expected vertical up=-15.0 discrete=-1, got {:?}",
        wl_rec.axis_events
    );
    assert!(
        wl_rec
            .axis_events
            .iter()
            .any(|&(ax, val, disc)| ax == 1 && (val - 15.0).abs() < 0.2 && disc == Some(1)),
        "expected horizontal right=+15.0 discrete=+1, got {:?}",
        wl_rec.axis_events
    );
    assert!(
        wl_rec
            .axis_events
            .iter()
            .any(|&(ax, val, disc)| ax == 0 && (val - 15.0).abs() < 0.2 && disc == Some(1)),
        "expected vertical down=+15.0 discrete=+1, got {:?}",
        wl_rec.axis_events
    );
    assert!(
        wl_rec
            .axis_events
            .iter()
            .all(|&(_, val, _)| val.abs() < 20.0),
        "wheel must NEVER be amplified 100x to 1500px: {:?}",
        wl_rec.axis_events
    );

    // 5) EIS backend with +100.0 wire -> 1.0 detent -> scroll_discrete(+120, -120), NOT 12000.
    let (ei_client, ei_server) = UnixStream::pair().unwrap();
    ei_server.set_nonblocking(true).unwrap();
    let ei_scrolls = Arc::new(Mutex::new(Vec::<(i32, i32)>::new()));
    let ei_scrolls_bg = Arc::clone(&ei_scrolls);
    let ei_srv = thread::spawn(move || {
        let ctx = eis::Context::new(ei_server).unwrap();
        let mut handshaker = EisHandshaker::new(&ctx, 1);
        let mut resp = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while resp.is_none() && Instant::now() < deadline {
            match ctx.read() {
                Ok(0) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => return,
            }
            while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                if let Ok(Some(r)) = handshaker.handle_request(req) {
                    resp = Some(r);
                    break;
                }
            }
        }
        let Some(resp) = resp else {
            return;
        };
        let seat = resp.connection.seat(1);
        seat.name("default");
        seat.capability(1 << 0, "ei_pointer");
        seat.capability(1 << 4, "ei_scroll");
        seat.done();
        let _ = ctx.flush();
        let mut created = false;
        let mut _held_objects: Vec<Box<dyn std::any::Any>> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match ctx.read() {
                Ok(0) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            }
            while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                match req {
                    eis::Request::Seat(_, eis::seat::Request::Bind { .. }) if !created => {
                        created = true;
                        let dev = seat.device(1);
                        dev.name("scroll");
                        dev.device_type(eis::device::DeviceType::Virtual);
                        let p_rel: eis::Pointer = dev.interface(1);
                        let scroll: eis::Scroll = dev.interface(1);
                        dev.done();
                        dev.resumed(2);
                        let _ = ctx.flush();
                        _held_objects.push(Box::new((dev, p_rel, scroll)));
                    }
                    eis::Request::Scroll(_, eis::scroll::Request::ScrollDiscrete { x, y }) => {
                        ei_scrolls_bg.lock().unwrap().push((x, y));
                    }
                    _ => {}
                }
            }
        }
    });
    {
        let mut ei = EiInputClient::from_stream(ei_client, "wheel-test").unwrap();
        ei.pointer_scroll(
            100.0 / PICO_WHEEL_UNITS_PER_DETENT,
            100.0 / PICO_WHEEL_UNITS_PER_DETENT,
        )
        .unwrap();
    }
    ei_srv.join().unwrap();
    let got_ei = ei_scrolls.lock().unwrap();
    assert!(
        got_ei.contains(&(120, -120)),
        "EIS scroll_discrete must be 1 detent (+120, -120), got {:?}",
        *got_ei
    );
}

#[test]
fn desktop_input_motion_flood_never_drops_buttons_keys_or_release_all() {
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    #[derive(Clone, Debug, PartialEq)]
    enum GatedEvent {
        Abs(String, f32, f32),
        Rel(f32, f32),
        Button(u32, bool),
        Scroll(f32, f32),
        Key(u16, bool),
        ReleaseAll,
    }

    let gate_rx = Arc::new(Mutex::new(Some(gate_rx)));
    let log = Arc::new(Mutex::new(Vec::<GatedEvent>::new()));

    struct GatedMockBackend {
        gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
        log: Arc<Mutex<Vec<GatedEvent>>>,
    }
    impl DesktopInputBackend for GatedMockBackend {
        fn tier(&self) -> DesktopInputTier {
            DesktopInputTier::Custom
        }
        fn update_displays(&mut self, _: &[DisplayTargetGeometry]) {}
        fn motion_absolute(&mut self, id: &str, x: f32, y: f32) -> Result<(), String> {
            if let Some(rx) = self.gate_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(3));
            }
            self.log
                .lock()
                .unwrap()
                .push(GatedEvent::Abs(id.to_owned(), x, y));
            Ok(())
        }
        fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
            self.log.lock().unwrap().push(GatedEvent::Rel(dx, dy));
            Ok(())
        }
        fn pointer_button(&mut self, btn: u32, pressed: bool) -> Result<(), String> {
            self.log
                .lock()
                .unwrap()
                .push(GatedEvent::Button(btn, pressed));
            Ok(())
        }
        fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
            self.log.lock().unwrap().push(GatedEvent::Scroll(dx, dy));
            Ok(())
        }
        fn key(&mut self, key: u16, pressed: bool) -> Result<(), String> {
            self.log.lock().unwrap().push(GatedEvent::Key(key, pressed));
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), String> {
            self.log.lock().unwrap().push(GatedEvent::ReleaseAll);
            Ok(())
        }
    }

    let mut injector = DesktopInputInjector::with_backend(Box::new(GatedMockBackend {
        gate_rx,
        log: Arc::clone(&log),
    }));

    // Trigger first motion to block the worker thread on the gate.
    injector.handle_motion_event(&MotionEvent {
        display_id: "DP-1".to_owned(),
        action: MOTION_ACTION_HOVER_MOVE,
        norm_x: 0.01,
        norm_y: 0.01,
        axis_type: 0,
        axis_value: 0,
        hmd_timestamp_ms: 0,
        source_or_tool_type: 0,
    });
    thread::sleep(Duration::from_millis(20));

    // Flood 2,000 high-frequency hover moves while worker is blocked, then click, flood 2,000
    // drag moves, release button, press/release key, and call release_all_pressed().
    for i in 0..2000u32 {
        let f = (i as f32) / 2000.0;
        injector.handle_motion_event(&MotionEvent {
            display_id: "DP-1".to_owned(),
            action: MOTION_ACTION_HOVER_MOVE,
            norm_x: f,
            norm_y: f,
            axis_type: 0,
            axis_value: 0,
            hmd_timestamp_ms: 0,
            source_or_tool_type: 0,
        });
    }
    injector.handle_motion_event(&MotionEvent {
        display_id: "DP-1".to_owned(),
        action: MOTION_ACTION_HOVER_MOVE,
        norm_x: 0.75,
        norm_y: 0.25,
        axis_type: 0,
        axis_value: 0,
        hmd_timestamp_ms: 0,
        source_or_tool_type: 0,
    });
    injector.handle_input_device_event(&InputDeviceEvent::mouse_button(1, true));
    for i in 0..2000u32 {
        let f = (i as f32) / 2000.0;
        injector.handle_motion_event(&MotionEvent {
            display_id: "DP-1".to_owned(),
            action: MOTION_ACTION_HOVER_MOVE,
            norm_x: f,
            norm_y: 0.5,
            axis_type: 0,
            axis_value: 0,
            hmd_timestamp_ms: 0,
            source_or_tool_type: 0,
        });
    }
    injector.handle_motion_event(&MotionEvent {
        display_id: "DP-1".to_owned(),
        action: MOTION_ACTION_HOVER_MOVE,
        norm_x: 0.85,
        norm_y: 0.35,
        axis_type: 0,
        axis_value: 0,
        hmd_timestamp_ms: 0,
        source_or_tool_type: 0,
    });
    injector.handle_input_device_event(&InputDeviceEvent::mouse_button(1, false));
    injector.handle_input_device_event(&InputDeviceEvent::keyboard_uinput(KEY_A, true));
    injector.handle_input_device_event(&InputDeviceEvent::keyboard_uinput(KEY_A, false));
    injector.release_all_pressed();

    // Release gate and wait for all critical events to drain.
    let _ = gate_tx.send(());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let g = log.lock().unwrap();
        if g.contains(&GatedEvent::ReleaseAll) && g.contains(&GatedEvent::Key(KEY_A, false)) {
            break;
        }
        drop(g);
        thread::sleep(Duration::from_millis(5));
    }
    injector.shutdown();

    let events = log.lock().unwrap();
    let btn_down_pos = events
        .iter()
        .position(|e| *e == GatedEvent::Button(BTN_LEFT, true))
        .expect("BTN_LEFT press must never be dropped");
    let btn_up_pos = events
        .iter()
        .position(|e| *e == GatedEvent::Button(BTN_LEFT, false))
        .expect("BTN_LEFT release must never be dropped");
    assert!(btn_down_pos > 0);
    assert!(
        matches!(&events[btn_down_pos - 1], GatedEvent::Abs(_, x, y) if (*x - 0.75).abs() < 0.01 && (*y - 0.25).abs() < 0.01),
        "latest hover motion must flush right before button press: {:?}",
        &events[btn_down_pos.saturating_sub(2)..=btn_down_pos]
    );
    assert!(
        matches!(&events[btn_up_pos - 1], GatedEvent::Abs(_, x, y) if (*x - 0.85).abs() < 0.01 && (*y - 0.35).abs() < 0.01),
        "latest drag motion must flush right before button release: {:?}",
        &events[btn_up_pos.saturating_sub(2)..=btn_up_pos]
    );
    assert!(events.contains(&GatedEvent::Key(KEY_A, true)));
    assert!(events.contains(&GatedEvent::Key(KEY_A, false)));
    assert!(events.contains(&GatedEvent::ReleaseAll));
}

#[test]
fn wayland_v2_cross_display_drag_releases_origin_pointer_and_zero_scroll_skips_axis_source() {
    let (client_sock, mut server_sock) = UnixStream::pair().expect("UnixStream::pair");
    #[derive(Default)]
    struct DualWlRec {
        output_ptrs: HashMap<u32, u32>, // ptr_obj_id -> output_obj_id
        output_names: HashMap<u32, String>,
        buttons: Vec<(u32, u32, u32)>, // (ptr_obj_id, button, state)
        frames: Vec<u32>,              // ptr_obj_id
        axis_sources: Vec<u32>,
    }
    let recorded = Arc::new(Mutex::new(DualWlRec::default()));
    let rec_bg = Arc::clone(&recorded);

    let srv = thread::spawn(move || {
        let _ = server_sock.set_read_timeout(Some(Duration::from_millis(50)));
        let mut buf = Vec::new();
        let mut fds = Vec::new();
        let mut registry_id = 0u32;
        let mut ptr_mgr_id = 0u32;
        let mut xdg_mgr_id = 0u32;
        let mut output_obj_names: HashMap<u32, (String, i32, i32, i32, i32)> = HashMap::new();
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if !recv_wl_chunk_with_fds(&server_sock, &mut buf, &mut fds) {
                break;
            }
            let mut cursor = 0usize;
            let mut reply = Vec::new();
            while buf.len() - cursor >= 8 {
                let obj = read_wl_u32(&buf, cursor);
                let word = read_wl_u32(&buf, cursor + 4);
                let op = (word & 0xffff) as u16;
                let sz = (word >> 16) as usize;
                if sz < 8 || buf.len() - cursor < sz {
                    break;
                }
                let body = &buf[cursor + 8..cursor + sz];
                cursor += sz;
                if obj == 1 {
                    if op == 0 {
                        let cb = read_wl_u32(body, 0);
                        encode_wl_message(&mut reply, cb, 0, &0u32.to_ne_bytes());
                        encode_wl_message(&mut reply, 1, 1, &cb.to_ne_bytes());
                    } else if op == 1 {
                        registry_id = read_wl_u32(body, 0);
                        for (name, iface, ver) in [
                            (1u32, "wl_seat", 7u32),
                            (2, "zwlr_virtual_pointer_manager_v1", 2),
                            (3, "zxdg_output_manager_v1", 3),
                            (10, "wl_output", 4),
                            (11, "wl_output", 4),
                        ] {
                            let mut g = Vec::new();
                            g.extend_from_slice(&name.to_ne_bytes());
                            encode_wl_string(&mut g, iface);
                            g.extend_from_slice(&ver.to_ne_bytes());
                            encode_wl_message(&mut reply, registry_id, 0, &g);
                        }
                    }
                } else if obj == registry_id && op == 0 {
                    let name = read_wl_u32(body, 0);
                    let slen = read_wl_u32(body, 4) as usize;
                    let padded = (slen + 3) & !3;
                    let new_id = read_wl_u32(body, 8 + padded + 4);
                    match name {
                        2 => ptr_mgr_id = new_id,
                        3 => xdg_mgr_id = new_id,
                        10 => {
                            output_obj_names.insert(new_id, ("DP-1".to_owned(), 0, 0, 1920, 1080));
                            rec_bg
                                .lock()
                                .unwrap()
                                .output_names
                                .insert(new_id, "DP-1".to_owned());
                            let mut nb = Vec::new();
                            encode_wl_string(&mut nb, "DP-1");
                            encode_wl_message(&mut reply, new_id, 4, &nb);
                            encode_wl_message(&mut reply, new_id, 2, &[]);
                        }
                        11 => {
                            output_obj_names
                                .insert(new_id, ("DP-2".to_owned(), 1920, 0, 2560, 1440));
                            rec_bg
                                .lock()
                                .unwrap()
                                .output_names
                                .insert(new_id, "DP-2".to_owned());
                            let mut nb = Vec::new();
                            encode_wl_string(&mut nb, "DP-2");
                            encode_wl_message(&mut reply, new_id, 4, &nb);
                            encode_wl_message(&mut reply, new_id, 2, &[]);
                        }
                        _ => {}
                    }
                } else if obj == xdg_mgr_id && op == 1 {
                    let xdg_id = read_wl_u32(body, 0);
                    let out_id = read_wl_u32(body, 4);
                    if let Some((name, x, y, w, h)) = output_obj_names.get(&out_id) {
                        let mut pos = Vec::new();
                        pos.extend_from_slice(&x.to_ne_bytes());
                        pos.extend_from_slice(&y.to_ne_bytes());
                        encode_wl_message(&mut reply, xdg_id, 0, &pos);
                        let mut szb = Vec::new();
                        szb.extend_from_slice(&w.to_ne_bytes());
                        szb.extend_from_slice(&h.to_ne_bytes());
                        encode_wl_message(&mut reply, xdg_id, 1, &szb);
                        let mut nb = Vec::new();
                        encode_wl_string(&mut nb, name);
                        encode_wl_message(&mut reply, xdg_id, 3, &nb);
                        encode_wl_message(&mut reply, xdg_id, 2, &[]);
                    }
                } else if obj == ptr_mgr_id && op == 2 {
                    // create_virtual_pointer_with_output(seat, output, id)
                    let out_id = read_wl_u32(body, 4);
                    let ptr_id = read_wl_u32(body, 8);
                    rec_bg.lock().unwrap().output_ptrs.insert(ptr_id, out_id);
                } else {
                    let mut g = rec_bg.lock().unwrap();
                    if g.output_ptrs.contains_key(&obj) {
                        match op {
                            2 => g
                                .buttons
                                .push((obj, read_wl_u32(body, 4), read_wl_u32(body, 8))),
                            4 => g.frames.push(obj),
                            5 => g.axis_sources.push(read_wl_u32(body, 0)),
                            _ => {}
                        }
                    }
                }
            }
            if cursor > 0 {
                buf.drain(0..cursor);
            }
            if !reply.is_empty() && server_sock.write_all(&reply).is_err() {
                break;
            }
        }
    });

    {
        let mut backend = WaylandVirtualInputBackend::from_socket(client_sock).unwrap();
        // Press BTN_LEFT on DP-1, drag onto DP-2, release BTN_LEFT -> MUST release on DP-1 pointer!
        backend.motion_absolute("DP-1", 0.5, 0.5).unwrap();
        backend.pointer_button(BTN_LEFT, true).unwrap();
        backend.motion_absolute("DP-2", 0.5, 0.5).unwrap();
        backend.pointer_button(BTN_LEFT, false).unwrap();

        // Press BTN_RIGHT on DP-1, move to DP-2, call release_all() -> MUST release on DP-1 pointer!
        backend.motion_absolute("DP-1", 0.25, 0.25).unwrap();
        backend.pointer_button(BTN_RIGHT, true).unwrap();
        backend.motion_absolute("DP-2", 0.75, 0.75).unwrap();
        backend.release_all().unwrap();

        // Zero / non-finite scrolls must NOT emit axis_source.
        backend.pointer_scroll(0.0, 0.0).unwrap();
        backend.pointer_scroll(f32::NAN, f32::INFINITY).unwrap();
    }
    srv.join().unwrap();

    let rec = recorded.lock().unwrap();
    let dp1_ptr = *rec
        .output_ptrs
        .iter()
        .find(|&(_, out_id)| rec.output_names.get(out_id).map(String::as_str) == Some("DP-1"))
        .expect("DP-1 pointer created")
        .0;
    let dp2_ptr = *rec
        .output_ptrs
        .iter()
        .find(|&(_, out_id)| rec.output_names.get(out_id).map(String::as_str) == Some("DP-2"))
        .expect("DP-2 pointer created")
        .0;

    assert!(
        rec.buttons.contains(&(dp1_ptr, BTN_LEFT, 1)),
        "DP-1 must receive BTN_LEFT pressed: {:?}",
        rec.buttons
    );
    assert!(
        rec.buttons.contains(&(dp1_ptr, BTN_LEFT, 0)),
        "DP-1 (origin pointer) must receive BTN_LEFT released after cross-display drag: {:?}",
        rec.buttons
    );
    assert!(
        !rec.buttons.contains(&(dp2_ptr, BTN_LEFT, 0)),
        "DP-2 must NOT receive stale BTN_LEFT release: {:?}",
        rec.buttons
    );
    assert!(
        rec.buttons.contains(&(dp1_ptr, BTN_RIGHT, 1))
            && rec.buttons.contains(&(dp1_ptr, BTN_RIGHT, 0)),
        "release_all() must release BTN_RIGHT on originating DP-1 pointer: {:?}",
        rec.buttons
    );
    assert!(
        rec.axis_sources.is_empty(),
        "empty/non-finite pointer_scroll must NEVER emit axis_source: {:?}",
        rec.axis_sources
    );
}

#[test]
fn eis_multimonitor_region_matching_by_connector_name_and_logical_geometry() {
    let (client_sock, server_sock) = UnixStream::pair().unwrap();
    server_sock.set_nonblocking(true).unwrap();
    let motion_abs = Arc::new(Mutex::new(Vec::<(f32, f32)>::new()));
    let motion_abs_bg = Arc::clone(&motion_abs);

    let srv = thread::spawn(move || {
        let ctx = eis::Context::new(server_sock).unwrap();
        let mut handshaker = EisHandshaker::new(&ctx, 1);
        let mut resp = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while resp.is_none() && Instant::now() < deadline {
            match ctx.read() {
                Ok(0) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => return,
            }
            while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                if let Ok(Some(r)) = handshaker.handle_request(req) {
                    resp = Some(r);
                    break;
                }
            }
        }
        let Some(resp) = resp else {
            return;
        };
        let seat = resp.connection.seat(1);
        seat.name("default");
        seat.capability(1 << 1, "ei_pointer_absolute");
        seat.done();
        let _ = ctx.flush();

        let mut created = false;
        let mut _held_objects: Vec<Box<dyn std::any::Any>> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match ctx.read() {
                Ok(0) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            }
            while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                match req {
                    eis::Request::Seat(_, eis::seat::Request::Bind { .. }) if !created => {
                        created = true;
                        let dev = seat.device(1);
                        dev.name("multi-abs");
                        dev.device_type(eis::device::DeviceType::Virtual);
                        // Region 0: matched by connector_name ("HDMI-A-1")
                        dev.region_mapping_id("HDMI-A-1");
                        dev.region(0, 0, 1920, 1080, 1.0);
                        // Region 1: no mapping_id, matched by logical geometry (1920, 0, 2560, 1440)
                        dev.region(1920, 0, 2560, 1440, 1.0);
                        let p_abs: eis::PointerAbsolute = dev.interface(1);
                        dev.done();
                        dev.resumed(2);
                        let _ = ctx.flush();
                        _held_objects.push(Box::new((dev, p_abs)));
                    }
                    eis::Request::PointerAbsolute(
                        _,
                        eis::pointer_absolute::Request::MotionAbsolute { x, y },
                    ) => {
                        motion_abs_bg.lock().unwrap().push((x, y));
                    }
                    _ => {}
                }
            }
        }
    });

    {
        let mut client = EiInputClient::from_stream(client_sock, "eis-region-match").unwrap();
        client.update_displays(&[
            DisplayTargetGeometry {
                display_id: "phys_primary".to_owned(),
                connector_name: "HDMI-A-1".to_owned(),
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "pico_vdisp_1_0".to_owned(),
                connector_name: "PICODisplay0".to_owned(),
                origin_x: 1920,
                origin_y: 0,
                width: 2560,
                height: 1440,
            },
        ]);
        client.motion_absolute("phys_primary", 0.5, 0.5).unwrap();
        client.motion_absolute("pico_vdisp_1_0", 0.5, 0.5).unwrap();
    }
    srv.join().unwrap();

    let got = motion_abs.lock().unwrap();
    assert_eq!(got.len(), 2, "expected 2 abs motions, got {:?}", *got);
    assert!((got[0].0 - 960.0).abs() < 1.0 && (got[0].1 - 540.0).abs() < 1.0);
    assert!(
        (got[1].0 - 3200.0).abs() < 1.0 && (got[1].1 - 720.0).abs() < 1.0,
        "virtual display must map to Region 1 (1920 + 1280 = 3200, 720), got {:?}",
        got[1]
    );
}

struct IsolatedRdDbusDaemon {
    child: Child,
    address: String,
}

impl IsolatedRdDbusDaemon {
    fn start(dir: &Path) -> Option<Self> {
        let sock_path = dir.join("rd_portal_dbus.sock");
        let addr = format!("unix:path={}", sock_path.display());
        let cfg_path = dir.join("rd_dbus.conf");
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
        fs::write(&cfg_path, conf).ok()?;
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

impl Drop for IsolatedRdDbusDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct MockRdPortalState {
    hang_start: bool,
    provide_streams: Vec<(u32, i32, i32, i32, i32, String)>,
    closed_sessions: Vec<String>,
    abs_calls: Vec<(u32, f64, f64)>,
    next_seq: AtomicU32,
}

struct MockRdSession {
    path: String,
    state: Arc<Mutex<MockRdPortalState>>,
}

#[zbus::interface(name = "org.freedesktop.portal.Session")]
impl MockRdSession {
    async fn close(&self) -> zbus::fdo::Result<()> {
        self.state
            .lock()
            .unwrap()
            .closed_sessions
            .push(self.path.clone());
        Ok(())
    }
}

struct MockRdPortal {
    state: Arc<Mutex<MockRdPortalState>>,
}

#[zbus::interface(name = "org.freedesktop.portal.RemoteDesktop")]
impl MockRdPortal {
    async fn create_session(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().map(|s| s.as_str()).unwrap_or(":1.0");
        let token = options
            .get("handle_token")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("tok");
        let req_path = portal_request_path_for_sender(sender, token);
        let seq = self
            .state
            .lock()
            .unwrap()
            .next_seq
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        let sess_path = format!("/org/freedesktop/portal/desktop/session/mock/rd_{seq}");
        let _ = conn
            .object_server()
            .at(
                sess_path.as_str(),
                MockRdSession {
                    path: sess_path.clone(),
                    state: Arc::clone(&self.state),
                },
            )
            .await;

        let conn_bg = conn.clone();
        let req_bg = req_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let mut res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            res.insert(
                "session_handle".to_owned(),
                zbus::zvariant::Value::from(sess_path),
            );
            let _ = conn_bg
                .emit_signal(
                    Option::<&str>::None,
                    req_bg.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, res),
                )
                .await;
        });

        Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
    }

    async fn select_devices(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        _session: zbus::zvariant::ObjectPath<'_>,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().map(|s| s.as_str()).unwrap_or(":1.0");
        let token = options
            .get("handle_token")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("tok");
        let req_path = portal_request_path_for_sender(sender, token);
        let conn_bg = conn.clone();
        let req_bg = req_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            let _ = conn_bg
                .emit_signal(
                    Option::<&str>::None,
                    req_bg.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, res),
                )
                .await;
        });
        Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
    }

    async fn start(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        _session: zbus::zvariant::ObjectPath<'_>,
        _parent: &str,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().map(|s| s.as_str()).unwrap_or(":1.0");
        let token = options
            .get("handle_token")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("tok");
        let req_path = portal_request_path_for_sender(sender, token);
        let (hang, streams_cfg) = {
            let g = self.state.lock().unwrap();
            (g.hang_start, g.provide_streams.clone())
        };
        if !hang {
            let conn_bg = conn.clone();
            let req_bg = req_path.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let mut res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
                let streams: Vec<(u32, HashMap<String, zbus::zvariant::OwnedValue>)> = streams_cfg
                    .into_iter()
                    .map(|(id, x, y, w, h, map_id)| {
                        let mut props: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
                        props.insert(
                            "position".to_owned(),
                            zbus::zvariant::OwnedValue::try_from(zbus::zvariant::Value::from((
                                x, y,
                            )))
                            .unwrap(),
                        );
                        props.insert(
                            "size".to_owned(),
                            zbus::zvariant::OwnedValue::try_from(zbus::zvariant::Value::from((
                                w, h,
                            )))
                            .unwrap(),
                        );
                        if !map_id.is_empty() {
                            props.insert(
                                "mapping_id".to_owned(),
                                zbus::zvariant::OwnedValue::try_from(zbus::zvariant::Value::from(
                                    map_id,
                                ))
                                .unwrap(),
                            );
                        }
                        (id, props)
                    })
                    .collect();
                if !streams.is_empty() {
                    res.insert("streams".to_owned(), zbus::zvariant::Value::from(streams));
                }
                let _ = conn_bg
                    .emit_signal(
                        Option::<&str>::None,
                        req_bg.as_str(),
                        "org.freedesktop.portal.Request",
                        "Response",
                        &(0u32, res),
                    )
                    .await;
            });
        }
        Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
    }

    async fn connect_to_eis(
        &self,
        _session: zbus::zvariant::ObjectPath<'_>,
        _options: HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
        Err(zbus::fdo::Error::NotSupported(
            "ConnectToEIS intentionally disabled in DBus fallback test".to_owned(),
        ))
    }

    async fn notify_pointer_motion_absolute(
        &self,
        _session: zbus::zvariant::ObjectPath<'_>,
        _options: HashMap<String, zbus::zvariant::OwnedValue>,
        stream: u32,
        x: f64,
        y: f64,
    ) -> zbus::fdo::Result<()> {
        self.state.lock().unwrap().abs_calls.push((stream, x, y));
        Ok(())
    }
}

struct MockRdScreenCast;

#[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
impl MockRdScreenCast {
    async fn select_sources(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        _session: zbus::zvariant::ObjectPath<'_>,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().map(|s| s.as_str()).unwrap_or(":1.0");
        let token = options
            .get("handle_token")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("tok");
        let req_path = portal_request_path_for_sender(sender, token);
        let conn_bg = conn.clone();
        let req_bg = req_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            let _ = conn_bg
                .emit_signal(
                    Option::<&str>::None,
                    req_bg.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, res),
                )
                .await;
        });
        Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portal_remote_desktop_timeout_cancel_rollback_and_valid_stream_id_dbus_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let Some(bus) = IsolatedRdDbusDaemon::start(tmp.path()) else {
        eprintln!("dbus-daemon not found; skipping isolated RemoteDesktop Portal test");
        return;
    };

    let state = Arc::new(Mutex::new(MockRdPortalState {
        hang_start: true,
        ..MockRdPortalState::default()
    }));
    let srv_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at(
            "/org/freedesktop/portal/desktop",
            MockRdPortal {
                state: Arc::clone(&state),
            },
        )
        .unwrap()
        .serve_at("/org/freedesktop/portal/desktop", MockRdScreenCast)
        .unwrap()
        .build()
        .await
        .unwrap();

    // 1) Request timeout -> auto-aborts and calls Session.Close rollback!
    let addr = bus.address.clone();
    let t0 = Instant::now();
    let timeout_res = tokio::task::spawn_blocking(move || {
        PortalRemoteDesktopBackend::connect_with_bus_address_and_timeouts(
            &addr,
            None,
            Duration::from_secs(2),
            Duration::from_millis(180),
            None,
        )
        .map(|_| ())
    })
    .await
    .unwrap();
    assert!(timeout_res.is_err(), "hanging Start must time out");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "timeout must return promptly"
    );
    assert_eq!(
        state.lock().unwrap().closed_sessions.len(),
        1,
        "timed-out RemoteDesktop session MUST be rolled back via Session.Close"
    );

    // 2) Shutdown cancellation -> wakes immediately and calls Session.Close rollback!
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let addr = bus.address.clone();
    let cancel_task = tokio::task::spawn_blocking(move || {
        PortalRemoteDesktopBackend::connect_with_bus_address_and_timeouts(
            &addr,
            None,
            Duration::from_secs(2),
            Duration::from_secs(30),
            Some(cancel_rx),
        )
        .map(|_| ())
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    let t_cancel = Instant::now();
    let _ = cancel_tx.send(true);
    let cancel_res = cancel_task.await.unwrap();
    assert!(cancel_res.is_err(), "cancelled Start must return Err");
    assert!(
        t_cancel.elapsed() < Duration::from_secs(1),
        "cancel must abort promptly without hanging on 30s timeout"
    );
    assert_eq!(
        state.lock().unwrap().closed_sessions.len(),
        2,
        "cancelled RemoteDesktop session MUST be rolled back via Session.Close"
    );

    // 3) No ConnectToEIS and no valid non-zero stream_id -> refuses stream=0, closes session!
    {
        let mut g = state.lock().unwrap();
        g.hang_start = false;
        g.provide_streams = vec![(0, 0, 0, 1920, 1080, "DP-1".to_owned())];
    }
    let addr = bus.address.clone();
    let zero_stream_res = tokio::task::spawn_blocking(move || {
        PortalRemoteDesktopBackend::connect_with_bus_address_and_timeouts(
            &addr,
            None,
            Duration::from_secs(2),
            Duration::from_secs(2),
            None,
        )
        .map(|_| ())
    })
    .await
    .unwrap();
    assert!(
        zero_stream_res.is_err(),
        "DBus fallback without non-zero ScreenCast stream_id must refuse stream=0 and fail over"
    );
    // Two-phase negotiation: Phase 1 session closed when ConnectToEIS failed (+1), then Phase 2
    // session closed when no valid non-zero stream_id was negotiated (+1) -> total 4 closed.
    assert_eq!(state.lock().unwrap().closed_sessions.len(), 4);
    assert!(state.lock().unwrap().abs_calls.is_empty());

    // 4) No ConnectToEIS + valid ScreenCast streams -> passes real non-zero stream_id per display!
    {
        let mut g = state.lock().unwrap();
        g.provide_streams = vec![
            (42, 0, 0, 1920, 1080, "DP-1".to_owned()),
            (99, 1920, 0, 2560, 1440, "DP-2".to_owned()),
        ];
    }
    let addr = bus.address.clone();
    tokio::task::spawn_blocking(move || {
        let mut backend = PortalRemoteDesktopBackend::connect_with_bus_address_and_timeouts(
            &addr,
            None,
            Duration::from_secs(2),
            Duration::from_secs(2),
            None,
        )
        .expect("DBus fallback with valid ScreenCast streams must succeed");
        assert_eq!(backend.tier(), DesktopInputTier::PortalRemoteDesktopDbus);
        backend.update_displays(&[
            DisplayTargetGeometry {
                display_id: "phys_0".to_owned(),
                connector_name: "DP-1".to_owned(),
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "phys_1".to_owned(),
                connector_name: "DP-2".to_owned(),
                origin_x: 1920,
                origin_y: 0,
                width: 2560,
                height: 1440,
            },
        ]);
        backend.motion_absolute("phys_0", 0.5, 0.5).unwrap();
        backend.motion_absolute("phys_1", 0.5, 0.25).unwrap();
        drop(backend);
    })
    .await
    .unwrap();

    let g = state.lock().unwrap();
    assert_eq!(g.abs_calls.len(), 2);
    assert_eq!(g.abs_calls[0].0, 42);
    assert!((g.abs_calls[0].1 - 960.0).abs() < 0.5 && (g.abs_calls[0].2 - 540.0).abs() < 0.5);
    assert_eq!(g.abs_calls[1].0, 99);
    assert!((g.abs_calls[1].1 - 1280.0).abs() < 0.5 && (g.abs_calls[1].2 - 360.0).abs() < 0.5);
    assert!(
        g.abs_calls.iter().all(|&(stream, _, _)| stream != 0),
        "NotifyPointerMotionAbsolute must NEVER pass stream=0: {:?}",
        g.abs_calls
    );
    // Phase 1 session closed before Phase 2 (+1) + Phase 2 session closed on drop (+1) -> total 6.
    assert_eq!(g.closed_sessions.len(), 6);
    drop(srv_conn);
}

// =============================================================================
// 9. Round 2 Review Regressions: P1-1, P1-2, P2-2, P2-3, P2-4, P2-5
// =============================================================================

#[derive(Clone)]
struct MockPhase2StreamSpec {
    stream_id: u32,
    position: (i32, i32),
    size: Option<(i32, i32)>,
    mapping_id: String,
}

#[derive(Default)]
struct StrictTwoPhaseRdState {
    support_eis: bool,
    start_response_code: u32,
    phase1_restore_token: Option<String>,
    select_sources_kills_session: bool,
    phase2_streams: Vec<MockPhase2StreamSpec>,
    select_sources_calls: usize,
    select_devices_restore_tokens: Vec<Option<String>>,
    start_calls: usize,
    closed_sessions: Vec<String>,
    killed_sessions: Vec<String>,
    abs_calls: Vec<(u32, f64, f64)>,
    discrete_scroll_calls: Vec<(u32, i32)>,
    eis_motion_abs: Vec<(f32, f32)>,
    next_seq: AtomicU32,
}

struct StrictRdSession {
    path: String,
    state: Arc<Mutex<StrictTwoPhaseRdState>>,
}

#[zbus::interface(name = "org.freedesktop.portal.Session")]
impl StrictRdSession {
    async fn close(&self) -> zbus::fdo::Result<()> {
        self.state
            .lock()
            .unwrap()
            .closed_sessions
            .push(self.path.clone());
        Ok(())
    }
}

struct StrictRdPortal {
    state: Arc<Mutex<StrictTwoPhaseRdState>>,
}

#[zbus::interface(name = "org.freedesktop.portal.RemoteDesktop")]
impl StrictRdPortal {
    async fn create_session(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().map(|s| s.as_str()).unwrap_or(":1.0");
        let token = options
            .get("handle_token")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("tok");
        let req_path = portal_request_path_for_sender(sender, token);
        let seq = self
            .state
            .lock()
            .unwrap()
            .next_seq
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        let sess_path = format!("/org/freedesktop/portal/desktop/session/strict/rd_{seq}");
        let _ = conn
            .object_server()
            .at(
                sess_path.as_str(),
                StrictRdSession {
                    path: sess_path.clone(),
                    state: Arc::clone(&self.state),
                },
            )
            .await;

        let conn_bg = conn.clone();
        let req_bg = req_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(8)).await;
            let mut res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            res.insert(
                "session_handle".to_owned(),
                zbus::zvariant::Value::from(sess_path),
            );
            let _ = conn_bg
                .emit_signal(
                    Option::<&str>::None,
                    req_bg.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, res),
                )
                .await;
        });
        Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
    }

    async fn select_devices(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        _session: zbus::zvariant::ObjectPath<'_>,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().map(|s| s.as_str()).unwrap_or(":1.0");
        let token = options
            .get("handle_token")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("tok");
        let rt = options
            .get("restore_token")
            .and_then(|v| <&str>::try_from(v).ok())
            .map(str::to_owned);
        self.state
            .lock()
            .unwrap()
            .select_devices_restore_tokens
            .push(rt);
        let req_path = portal_request_path_for_sender(sender, token);
        let conn_bg = conn.clone();
        let req_bg = req_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(8)).await;
            let res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            let _ = conn_bg
                .emit_signal(
                    Option::<&str>::None,
                    req_bg.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, res),
                )
                .await;
        });
        Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
    }

    async fn start(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        session: zbus::zvariant::ObjectPath<'_>,
        _parent: &str,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().map(|s| s.as_str()).unwrap_or(":1.0");
        let token = options
            .get("handle_token")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("tok");
        let req_path = portal_request_path_for_sender(sender, token);
        let (was_killed, resp_code, rt_opt, streams_cfg, sc_called) = {
            let mut g = self.state.lock().unwrap();
            g.start_calls += 1;
            let killed = g.killed_sessions.iter().any(|s| s == session.as_str());
            (
                killed,
                g.start_response_code,
                g.phase1_restore_token.clone(),
                g.phase2_streams.clone(),
                g.select_sources_calls > 0,
            )
        };
        if was_killed {
            return Err(zbus::fdo::Error::Failed(
                "session was closed because ScreenCast.SelectSources failed".to_owned(),
            ));
        }

        let conn_bg = conn.clone();
        let req_bg = req_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(8)).await;
            let mut res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            if resp_code == 0 {
                if let Some(rt) = rt_opt {
                    res.insert("restore_token".to_owned(), zbus::zvariant::Value::from(rt));
                }
                if sc_called && !streams_cfg.is_empty() {
                    let streams: Vec<(u32, HashMap<String, zbus::zvariant::OwnedValue>)> =
                        streams_cfg
                            .into_iter()
                            .map(|spec| {
                                let MockPhase2StreamSpec {
                                    stream_id: id,
                                    position: (x, y),
                                    size: size_opt,
                                    mapping_id: map_id,
                                } = spec;
                                let mut props: HashMap<String, zbus::zvariant::OwnedValue> =
                                    HashMap::new();
                                props.insert(
                                    "position".to_owned(),
                                    zbus::zvariant::OwnedValue::try_from(
                                        zbus::zvariant::Value::from((x, y)),
                                    )
                                    .unwrap(),
                                );
                                if let Some((w, h)) = size_opt {
                                    props.insert(
                                        "size".to_owned(),
                                        zbus::zvariant::OwnedValue::try_from(
                                            zbus::zvariant::Value::from((w, h)),
                                        )
                                        .unwrap(),
                                    );
                                }
                                if !map_id.is_empty() {
                                    props.insert(
                                        "mapping_id".to_owned(),
                                        zbus::zvariant::OwnedValue::try_from(
                                            zbus::zvariant::Value::from(map_id),
                                        )
                                        .unwrap(),
                                    );
                                }
                                (id, props)
                            })
                            .collect();
                    res.insert("streams".to_owned(), zbus::zvariant::Value::from(streams));
                }
            }
            let _ = conn_bg
                .emit_signal(
                    Option::<&str>::None,
                    req_bg.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(resp_code, res),
                )
                .await;
        });
        Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
    }

    #[zbus(name = "ConnectToEIS")]
    async fn connect_to_eis(
        &self,
        _session: zbus::zvariant::ObjectPath<'_>,
        _options: HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
        let support_eis = self.state.lock().unwrap().support_eis;
        if !support_eis {
            return Err(zbus::fdo::Error::NotSupported(
                "ConnectToEIS not supported by mock portal".to_owned(),
            ));
        }
        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        let _ = server_sock.set_nonblocking(true);
        let state_bg = Arc::clone(&self.state);
        thread::spawn(move || {
            let Ok(ctx) = eis::Context::new(server_sock) else {
                return;
            };
            let mut handshaker = EisHandshaker::new(&ctx, 1);
            let mut resp = None;
            let deadline = Instant::now() + Duration::from_secs(3);
            while resp.is_none() && Instant::now() < deadline {
                match ctx.read() {
                    Ok(0) => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => return,
                }
                while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                    if let Ok(Some(r)) = handshaker.handle_request(req) {
                        resp = Some(r);
                        break;
                    }
                }
            }
            let Some(resp) = resp else {
                return;
            };
            let seat = resp.connection.seat(1);
            seat.name("default");
            seat.capability(1 << 1, "ei_pointer_absolute");
            seat.done();
            let _ = ctx.flush();
            let mut created = false;
            let mut _held: Vec<Box<dyn std::any::Any>> = Vec::new();
            while Instant::now() < deadline {
                match ctx.read() {
                    Ok(0) => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                }
                while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                    match req {
                        eis::Request::Seat(_, eis::seat::Request::Bind { .. }) if !created => {
                            created = true;
                            let dev = seat.device(1);
                            dev.name("strict-eis-abs");
                            dev.device_type(eis::device::DeviceType::Virtual);
                            dev.region_mapping_id("DP-1");
                            dev.region(0, 0, 1920, 1080, 1.0);
                            let p_abs: eis::PointerAbsolute = dev.interface(1);
                            dev.done();
                            dev.resumed(2);
                            let _ = ctx.flush();
                            _held.push(Box::new((dev, p_abs)));
                        }
                        eis::Request::PointerAbsolute(
                            _,
                            eis::pointer_absolute::Request::MotionAbsolute { x, y },
                        ) => {
                            state_bg.lock().unwrap().eis_motion_abs.push((x, y));
                        }
                        _ => {}
                    }
                }
            }
        });
        let owned: OwnedFd = client_sock.into();
        Ok(owned.into())
    }

    async fn notify_pointer_motion_absolute(
        &self,
        _session: zbus::zvariant::ObjectPath<'_>,
        _options: HashMap<String, zbus::zvariant::OwnedValue>,
        stream: u32,
        x: f64,
        y: f64,
    ) -> zbus::fdo::Result<()> {
        self.state.lock().unwrap().abs_calls.push((stream, x, y));
        Ok(())
    }

    async fn notify_pointer_axis_discrete(
        &self,
        _session: zbus::zvariant::ObjectPath<'_>,
        _options: HashMap<String, zbus::zvariant::OwnedValue>,
        axis: u32,
        steps: i32,
    ) -> zbus::fdo::Result<()> {
        self.state
            .lock()
            .unwrap()
            .discrete_scroll_calls
            .push((axis, steps));
        Ok(())
    }
}

struct StrictRdScreenCast {
    state: Arc<Mutex<StrictTwoPhaseRdState>>,
}

#[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
impl StrictRdScreenCast {
    async fn select_sources(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        session: zbus::zvariant::ObjectPath<'_>,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let kills = {
            let mut g = self.state.lock().unwrap();
            g.select_sources_calls += 1;
            if g.select_sources_kills_session {
                g.killed_sessions.push(session.as_str().to_owned());
                true
            } else {
                false
            }
        };
        let sender = hdr.sender().map(|s| s.as_str()).unwrap_or(":1.0");
        let token = options
            .get("handle_token")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("tok");
        let req_path = portal_request_path_for_sender(sender, token);
        let conn_bg = conn.clone();
        let req_bg = req_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(8)).await;
            let code = if kills { 2u32 } else { 0u32 };
            let res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            let _ = conn_bg
                .emit_signal(
                    Option::<&str>::None,
                    req_bg.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(code, res),
                )
                .await;
        });
        Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portal_remote_desktop_phase1_eis_never_calls_screencast_and_user_cancel_does_not_reprompt()
{
    let tmp = tempfile::tempdir().unwrap();
    let Some(bus) = IsolatedRdDbusDaemon::start(tmp.path()) else {
        eprintln!("dbus-daemon not found; skipping isolated RemoteDesktop P1-1 test");
        return;
    };

    // Case A: ConnectToEIS supported, and any ScreenCast.SelectSources call would kill the session
    // (mirroring xdg-desktop-portal src/screen-cast.c:370). Phase 1 MUST make ZERO ScreenCast calls
    // and succeed directly via ConnectToEIS.
    let state = Arc::new(Mutex::new(StrictTwoPhaseRdState {
        support_eis: true,
        start_response_code: 0,
        phase1_restore_token: Some("rt_eis_ok".to_owned()),
        select_sources_kills_session: true,
        ..StrictTwoPhaseRdState::default()
    }));
    let srv_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at(
            "/org/freedesktop/portal/desktop",
            StrictRdPortal {
                state: Arc::clone(&state),
            },
        )
        .unwrap()
        .serve_at(
            "/org/freedesktop/portal/desktop",
            StrictRdScreenCast {
                state: Arc::clone(&state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let addr = bus.address.clone();
    tokio::task::spawn_blocking(move || {
        let mut backend = PortalRemoteDesktopBackend::connect_with_bus_address_and_timeouts(
            &addr,
            Some("cached_prev_tok"),
            Duration::from_secs(2),
            Duration::from_secs(2),
            None,
        )
        .expect("Phase 1 EIS path MUST succeed without calling ScreenCast.SelectSources");
        assert_eq!(backend.tier(), DesktopInputTier::PortalRemoteDesktopEis);
        assert_eq!(backend.restore_token(), Some("rt_eis_ok"));
        backend.motion_absolute("DP-1", 0.5, 0.25).unwrap();
        thread::sleep(Duration::from_millis(40));
        drop(backend);
    })
    .await
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().eis_motion_abs.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    {
        let g = state.lock().unwrap();
        assert_eq!(
            g.select_sources_calls, 0,
            "Phase 1 EIS path MUST make ZERO ScreenCast.SelectSources calls"
        );
        assert_eq!(g.start_calls, 1);
        assert_eq!(
            g.select_devices_restore_tokens,
            vec![Some("cached_prev_tok".to_owned())]
        );
        assert!(
            g.eis_motion_abs
                .iter()
                .any(|&(x, y)| (x - 960.0).abs() < 1.0 && (y - 270.0).abs() < 1.0),
            "expected EIS absolute motion (960, 270), got {:?}",
            g.eis_motion_abs
        );
        assert_eq!(g.closed_sessions.len(), 1);
    }

    // Case B: User cancels/rejects Phase 1 Start (response code == 1) -> closes session and returns
    // immediately without prompting a second time or invoking ScreenCast.
    {
        let mut g = state.lock().unwrap();
        g.support_eis = false;
        g.start_response_code = 1;
        g.start_calls = 0;
        g.select_sources_calls = 0;
        g.closed_sessions.clear();
    }
    let addr = bus.address.clone();
    let cancel_res = tokio::task::spawn_blocking(move || {
        PortalRemoteDesktopBackend::connect_with_bus_address_and_timeouts(
            &addr,
            None,
            Duration::from_secs(2),
            Duration::from_secs(2),
            None,
        )
        .map(|_| ())
    })
    .await
    .unwrap();
    assert!(cancel_res.is_err(), "user-cancelled Start must fail");
    {
        let g = state.lock().unwrap();
        assert_eq!(
            g.start_calls, 1,
            "user-cancelled Start MUST NOT open a second authorization prompt"
        );
        assert_eq!(g.select_sources_calls, 0);
        assert_eq!(g.closed_sessions.len(), 1);
    }
    drop(srv_conn);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portal_remote_desktop_phase2_dbus_fallback_clamps_bounds_and_rejects_missing_size() {
    let tmp = tempfile::tempdir().unwrap();
    let Some(bus) = IsolatedRdDbusDaemon::start(tmp.path()) else {
        eprintln!("dbus-daemon not found; skipping isolated RemoteDesktop P1-1 phase2 test");
        return;
    };

    // Case A: ConnectToEIS unsupported -> Phase 1 closed -> Phase 2 returns stream WITHOUT `size`
    // metadata -> MUST reject stream (never assume 1920x1080) and close both sessions!
    let state = Arc::new(Mutex::new(StrictTwoPhaseRdState {
        support_eis: false,
        start_response_code: 0,
        phase1_restore_token: Some("rt_phase1_reuse".to_owned()),
        select_sources_kills_session: false,
        phase2_streams: vec![
            MockPhase2StreamSpec {
                stream_id: 55,
                position: (0, 0),
                size: None,
                mapping_id: "DP-1".to_owned(),
            },
            MockPhase2StreamSpec {
                stream_id: 56,
                position: (0, 0),
                size: Some((0, 1080)),
                mapping_id: "DP-2".to_owned(),
            },
        ],
        ..StrictTwoPhaseRdState::default()
    }));
    let srv_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at(
            "/org/freedesktop/portal/desktop",
            StrictRdPortal {
                state: Arc::clone(&state),
            },
        )
        .unwrap()
        .serve_at(
            "/org/freedesktop/portal/desktop",
            StrictRdScreenCast {
                state: Arc::clone(&state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let addr = bus.address.clone();
    let missing_size_res = tokio::task::spawn_blocking(move || {
        PortalRemoteDesktopBackend::connect_with_bus_address_and_timeouts(
            &addr,
            None,
            Duration::from_secs(2),
            Duration::from_secs(2),
            None,
        )
        .map(|_| ())
    })
    .await
    .unwrap();
    assert!(
        missing_size_res.is_err(),
        "streams missing positive `size` metadata must be rejected instead of assuming 1920x1080"
    );
    {
        let g = state.lock().unwrap();
        assert_eq!(g.select_sources_calls, 1);
        assert_eq!(
            g.closed_sessions.len(),
            2,
            "both Phase 1 and Phase 2 sessions must be closed cleanly"
        );
    }

    // Case B: Valid positive `size` (1920x1080) -> Phase 1 closed cleanly, Phase 2 reuses Phase 1
    // restore_token, norm=(1.0, 1.0) strictly satisfies x < width && y < height, and two 0.5
    // detent scrolls accumulate into 1 discrete NotifyPointerAxisDiscrete step!
    {
        let mut g = state.lock().unwrap();
        g.select_sources_calls = 0;
        g.select_devices_restore_tokens.clear();
        g.closed_sessions.clear();
        g.abs_calls.clear();
        g.discrete_scroll_calls.clear();
        g.phase2_streams = vec![MockPhase2StreamSpec {
            stream_id: 77,
            position: (0, 0),
            size: Some((1920, 1080)),
            mapping_id: "DP-1".to_owned(),
        }];
    }

    let addr = bus.address.clone();
    tokio::task::spawn_blocking(move || {
        let mut backend = PortalRemoteDesktopBackend::connect_with_bus_address_and_timeouts(
            &addr,
            None,
            Duration::from_secs(2),
            Duration::from_secs(2),
            None,
        )
        .expect("Phase 2 DBus fallback with positive size must succeed");
        assert_eq!(backend.tier(), DesktopInputTier::PortalRemoteDesktopDbus);
        backend.motion_absolute("DP-1", 1.0, 1.0).unwrap();
        backend.motion_absolute("DP-1", 0.0, 0.0).unwrap();
        // Fractional scroll accumulation: two +0.5 UP detents -> single -1 vertical discrete step.
        backend.pointer_scroll(0.0, 0.5).unwrap();
        backend.pointer_scroll(0.0, 0.5).unwrap();
        drop(backend);
    })
    .await
    .unwrap();

    let g = state.lock().unwrap();
    assert_eq!(g.select_sources_calls, 1);
    assert_eq!(
        g.select_devices_restore_tokens,
        vec![None, Some("rt_phase1_reuse".to_owned())],
        "Phase 2 SelectDevices must reuse restore_token obtained from Phase 1 Start"
    );
    assert_eq!(g.abs_calls.len(), 2);
    assert_eq!(g.abs_calls[0].0, 77);
    assert!(
        g.abs_calls[0].1 >= 0.0 && g.abs_calls[0].1 < 1920.0 && g.abs_calls[0].1 > 1919.0,
        "norm_x=1.0 must clamp strictly below width 1920.0: {:?}",
        g.abs_calls[0]
    );
    assert!(
        g.abs_calls[0].2 >= 0.0 && g.abs_calls[0].2 < 1080.0 && g.abs_calls[0].2 > 1079.0,
        "norm_y=1.0 must clamp strictly below height 1080.0: {:?}",
        g.abs_calls[0]
    );
    assert_eq!(g.abs_calls[1], (77, 0.0, 0.0));
    assert_eq!(
        g.discrete_scroll_calls,
        vec![(0u32, -1i32)],
        "two +0.5 detents must accumulate into one vertical discrete step (-1)"
    );
    assert_eq!(
        g.closed_sessions.len(),
        2,
        "Phase 1 session closed before Phase 2, and Phase 2 closed on drop"
    );
    drop(srv_conn);
}

#[tokio::test]
async fn multi_display_cursor_style_out_of_order_hidden_and_virtual_display_cleanup() {
    // Part A: Pure unit test of MultiDisplayCursorStyleTracker state transitions.
    let mut tracker = MultiDisplayCursorStyleTracker::new();
    // 1) A reports Default -> emits Default
    assert_eq!(
        tracker.observe("phys_a", MouseCursorStyle::Default),
        Some(MouseCursorStyle::Default)
    );
    // 2) B arrives FIRST reporting Text -> emits Text
    assert_eq!(
        tracker.observe("virt_b", MouseCursorStyle::Text),
        Some(MouseCursorStyle::Text)
    );
    // 3) A arrives LATE reporting Hidden (Unknown) -> MUST stay Text, NEVER emit Unknown(0)!
    assert_eq!(tracker.observe("phys_a", MouseCursorStyle::Unknown), None);
    assert_eq!(tracker.last_emitted(), Some(MouseCursorStyle::Text));
    assert_eq!(tracker.active_display(), Some("virt_b"));
    // 4) B reports Hidden -> now ALL displays are Hidden -> emits Unknown(0)!
    assert_eq!(
        tracker.observe("virt_b", MouseCursorStyle::Unknown),
        Some(MouseCursorStyle::Unknown)
    );
    // 5) Virtual display B acquires cursor (Hand), then B is closed -> clears B & emits Unknown(0).
    assert_eq!(
        tracker.observe("virt_b", MouseCursorStyle::Hand),
        Some(MouseCursorStyle::Hand)
    );
    assert_eq!(
        tracker.remove_display("virt_b"),
        Some(MouseCursorStyle::Unknown)
    );
    assert_eq!(tracker.tracked_display_count(), 1);
    assert_eq!(tracker.active_display(), None);

    // Part B: Full DaemonCore Ch1 wire verification (out-of-order Hidden + virtual display removal).
    let shm_name = format!("pico-stage-a-p12-cur-{}", std::process::id());
    let shm = Arc::new(TrackingShmWriter::create(&shm_name).expect("create TrackingShmWriter"));
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (mut peer_tcp, (agent_tcp, peer_addr)) =
        tokio::try_join!(tokio::net::TcpStream::connect(addr), listener.accept(),).unwrap();

    let (inbound_tx, _inbound_rx) = mpsc::channel::<TransportInboundEvent>(64);
    let conn_id = core.allocate_conn_id();
    core.attach_new_transport(attach_tcp_stream(
        conn_id,
        agent_tcp,
        peer_addr,
        generate_prc1_token(),
        false,
        Duration::from_secs(60),
        inbound_tx,
    ));
    core.channel_table.register_switch_control(1, &[2]).unwrap();
    let grant = core.media_gate.grant();
    let session_gen = grant.generation();
    let mut session = AuthorizedSession::new(
        "PICO 4 Ultra".to_owned(),
        "127.0.0.1".to_owned(),
        grant,
        Arc::clone(&shm),
    )
    .with_physical_displays(vec![PhysicalDisplayInfo::headless_fallback()]);
    session.video_streaming_active = true;
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    // A -> Arrow(1), B -> Text(2), A late Hidden -> suppressed, B Hidden -> Unknown(0),
    // B -> Hand(4), close virt_b -> Unknown(0).
    core.handle_desktop_cursor_style(DesktopCursorStyleUpdate {
        session_gen,
        display_id: "phys_a".to_owned(),
        style: MouseCursorStyle::Default,
    });
    core.handle_desktop_cursor_style(DesktopCursorStyleUpdate {
        session_gen,
        display_id: "virt_b".to_owned(),
        style: MouseCursorStyle::Text,
    });
    core.handle_desktop_cursor_style(DesktopCursorStyleUpdate {
        session_gen,
        display_id: "phys_a".to_owned(),
        style: MouseCursorStyle::Unknown,
    });
    core.handle_desktop_cursor_style(DesktopCursorStyleUpdate {
        session_gen,
        display_id: "virt_b".to_owned(),
        style: MouseCursorStyle::Unknown,
    });
    core.handle_desktop_cursor_style(DesktopCursorStyleUpdate {
        session_gen,
        display_id: "virt_b".to_owned(),
        style: MouseCursorStyle::Hand,
    });
    core.remove_desktop_cursor_display("virt_b");

    use tokio::io::AsyncReadExt as _;
    let mut emitted_styles = Vec::new();
    let mut wire_buf = BytesMut::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while emitted_styles.len() < 5 && Instant::now() < deadline {
        let mut tmp = [0u8; 512];
        if let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(100), peer_tcp.read(&mut tmp)).await
            && n > 0
        {
            wire_buf.extend_from_slice(&tmp[..n]);
            while let Ok(Some(mux)) = try_decode_mux_frame(&mut wire_buf) {
                if mux.channel == 1
                    && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::MouseCursorStyle(ev))) =
                        decode_ch1_event(&mux.payload)
                {
                    emitted_styles.push(ev.cursor_style);
                }
            }
        }
    }
    assert_eq!(
        emitted_styles,
        vec![
            MouseCursorStyle::Default.as_i32(),
            MouseCursorStyle::Text.as_i32(),
            MouseCursorStyle::Unknown.as_i32(),
            MouseCursorStyle::Hand.as_i32(),
            MouseCursorStyle::Unknown.as_i32(),
        ],
        "late Hidden from display A must NOT emit Unknown(0) while display B is visible"
    );
}

#[test]
fn eis_multi_device_absolute_pointer_selection_and_fractional_scroll_accumulator() {
    let (client_sock, server_sock) = UnixStream::pair().unwrap();
    server_sock.set_nonblocking(true).unwrap();
    let motion_per_dev = Arc::new(Mutex::new(Vec::<(u32, f32, f32)>::new()));
    let scrolls = Arc::new(Mutex::new(Vec::<(i32, i32)>::new()));
    let motion_bg = Arc::clone(&motion_per_dev);
    let scrolls_bg = Arc::clone(&scrolls);

    let srv = thread::spawn(move || {
        let ctx = eis::Context::new(server_sock).unwrap();
        let mut handshaker = EisHandshaker::new(&ctx, 1);
        let mut resp = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while resp.is_none() && Instant::now() < deadline {
            match ctx.read() {
                Ok(0) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => return,
            }
            while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                if let Ok(Some(r)) = handshaker.handle_request(req) {
                    resp = Some(r);
                    break;
                }
            }
        }
        let Some(resp) = resp else {
            return;
        };
        let seat = resp.connection.seat(1);
        seat.name("default");
        seat.capability(1 << 1, "ei_pointer_absolute");
        seat.capability(1 << 4, "ei_scroll");
        seat.done();
        let _ = ctx.flush();

        let mut created = false;
        let mut abs_dev_map: HashMap<eis::PointerAbsolute, u32> = HashMap::new();
        let mut _held: Vec<Box<dyn std::any::Any>> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match ctx.read() {
                Ok(0) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            }
            while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                match req {
                    eis::Request::Seat(_, eis::seat::Request::Bind { .. }) if !created => {
                        created = true;
                        // Device 1: DP-1 (0, 0, 1920, 1080) + scroll
                        let dev1 = seat.device(1);
                        dev1.name("abs-dev-1");
                        dev1.device_type(eis::device::DeviceType::Virtual);
                        dev1.region_mapping_id("DP-1");
                        dev1.region(0, 0, 1920, 1080, 1.0);
                        let p_abs1: eis::PointerAbsolute = dev1.interface(1);
                        let sc1: eis::Scroll = dev1.interface(1);
                        dev1.done();
                        dev1.resumed(2);
                        abs_dev_map.insert(p_abs1.clone(), 1);

                        // Device 2: separate PointerAbsolute device for PICODisplay0 (1920, 0, 2560, 1440)
                        let dev2 = seat.device(1);
                        dev2.name("abs-dev-2");
                        dev2.device_type(eis::device::DeviceType::Virtual);
                        dev2.region_mapping_id("PICODisplay0");
                        dev2.region(1920, 0, 2560, 1440, 1.0);
                        let p_abs2: eis::PointerAbsolute = dev2.interface(1);
                        dev2.done();
                        dev2.resumed(3);
                        abs_dev_map.insert(p_abs2.clone(), 2);

                        let _ = ctx.flush();
                        _held.push(Box::new((dev1, p_abs1, sc1, dev2, p_abs2)));
                    }
                    eis::Request::PointerAbsolute(
                        obj,
                        eis::pointer_absolute::Request::MotionAbsolute { x, y },
                    ) => {
                        let dev_tag = abs_dev_map.get(&obj).copied().unwrap_or(0);
                        motion_bg.lock().unwrap().push((dev_tag, x, y));
                    }
                    eis::Request::Scroll(_, eis::scroll::Request::ScrollDiscrete { x, y }) => {
                        scrolls_bg.lock().unwrap().push((x, y));
                    }
                    _ => {}
                }
            }
        }
    });

    {
        let mut client = EiInputClient::from_stream(client_sock, "multi-abs-test").unwrap();
        client.update_displays(&[
            DisplayTargetGeometry {
                display_id: "phys_0".to_owned(),
                connector_name: "DP-1".to_owned(),
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "virt_0".to_owned(),
                connector_name: "PICODisplay0".to_owned(),
                origin_x: 1920,
                origin_y: 0,
                width: 2560,
                height: 1440,
            },
        ]);
        client.motion_absolute("phys_0", 0.5, 0.5).unwrap();
        client.motion_absolute("virt_0", 0.5, 0.5).unwrap();
        // Two 0.5-detent vertical scrolls -> two -60 value120 discrete steps; two tiny 1/240
        // detents (0.5 value120 each) accumulate into a single -1 value120 step.
        client.pointer_scroll(0.0, 0.5).unwrap();
        client.pointer_scroll(0.0, 0.5).unwrap();
        client.pointer_scroll(0.0, 1.0 / 240.0).unwrap();
        client.pointer_scroll(0.0, 1.0 / 240.0).unwrap();
    }
    srv.join().unwrap();

    let motions = motion_per_dev.lock().unwrap();
    assert_eq!(motions.len(), 2, "expected 2 motions, got {:?}", *motions);
    assert_eq!(motions[0].0, 1, "phys_0 must route to Device 1");
    assert!((motions[0].1 - 960.0).abs() < 1.0 && (motions[0].2 - 540.0).abs() < 1.0);
    assert_eq!(motions[1].0, 2, "virt_0 must route to Device 2");
    assert!((motions[1].1 - 3200.0).abs() < 1.0 && (motions[1].2 - 720.0).abs() < 1.0);

    let sc = scrolls.lock().unwrap();
    assert_eq!(
        *sc,
        vec![(0, -60), (0, -60), (0, -1)],
        "expected accumulated EIS discrete scroll events"
    );
}

#[test]
fn wayland_button_idempotency_hotunplug_flush_and_fractional_scroll_accumulator() {
    let (client_sock, mut server_sock) = UnixStream::pair().unwrap();

    #[derive(Default)]
    struct HotUnplugRec {
        output_ptrs: HashMap<u32, u32>,
        output_names: HashMap<u32, String>,
        buttons: Vec<(u32, u32, u32)>,
        axis_discretes: Vec<(u32, i32)>,
    }
    let rec = Arc::new(Mutex::new(HotUnplugRec::default()));
    let rec_bg = Arc::clone(&rec);
    let (unplug_tx, unplug_rx) = std::sync::mpsc::channel::<()>();

    let srv = thread::spawn(move || {
        let _ = server_sock.set_read_timeout(Some(Duration::from_millis(30)));
        let mut buf = Vec::new();
        let mut fds = Vec::new();
        let mut registry_id = 0u32;
        let mut ptr_mgr_id = 0u32;
        let mut xdg_mgr_id = 0u32;
        let mut output_obj_names: HashMap<u32, (String, i32, i32, i32, i32)> = HashMap::new();
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if unplug_rx.try_recv().is_ok() && registry_id != 0 {
                // wl_registry::global_remove(name=11) -> hot-unplug DP-2!
                let mut rm = Vec::new();
                encode_wl_message(&mut rm, registry_id, 1, &11u32.to_ne_bytes());
                let _ = server_sock.write_all(&rm);
            }
            let mut pfd = libc::pollfd {
                fd: server_sock.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `&raw mut pfd` is a valid 1-element pollfd for open `server_sock`.
            let prc = unsafe { libc::poll(&raw mut pfd, 1, 15) };
            if prc == 0 {
                continue;
            }
            if prc < 0 || !recv_wl_chunk_with_fds(&server_sock, &mut buf, &mut fds) {
                break;
            }
            let mut cursor = 0usize;
            let mut reply = Vec::new();
            while buf.len() - cursor >= 8 {
                let obj = read_wl_u32(&buf, cursor);
                let word = read_wl_u32(&buf, cursor + 4);
                let op = (word & 0xffff) as u16;
                let sz = (word >> 16) as usize;
                if sz < 8 || buf.len() - cursor < sz {
                    break;
                }
                let body = &buf[cursor + 8..cursor + sz];
                cursor += sz;
                if obj == 1 {
                    if op == 0 {
                        let cb = read_wl_u32(body, 0);
                        encode_wl_message(&mut reply, cb, 0, &0u32.to_ne_bytes());
                        encode_wl_message(&mut reply, 1, 1, &cb.to_ne_bytes());
                    } else if op == 1 {
                        registry_id = read_wl_u32(body, 0);
                        for (name, iface, ver) in [
                            (1u32, "wl_seat", 7u32),
                            (2, "zwlr_virtual_pointer_manager_v1", 2),
                            (3, "zxdg_output_manager_v1", 3),
                            (10, "wl_output", 4),
                            (11, "wl_output", 4),
                        ] {
                            let mut g = Vec::new();
                            g.extend_from_slice(&name.to_ne_bytes());
                            encode_wl_string(&mut g, iface);
                            g.extend_from_slice(&ver.to_ne_bytes());
                            encode_wl_message(&mut reply, registry_id, 0, &g);
                        }
                    }
                } else if obj == registry_id && op == 0 {
                    let name = read_wl_u32(body, 0);
                    let slen = read_wl_u32(body, 4) as usize;
                    let padded = (slen + 3) & !3;
                    let new_id = read_wl_u32(body, 8 + padded + 4);
                    match name {
                        2 => ptr_mgr_id = new_id,
                        3 => xdg_mgr_id = new_id,
                        10 => {
                            output_obj_names.insert(new_id, ("DP-1".to_owned(), 0, 0, 1920, 1080));
                            rec_bg
                                .lock()
                                .unwrap()
                                .output_names
                                .insert(new_id, "DP-1".to_owned());
                            let mut nb = Vec::new();
                            encode_wl_string(&mut nb, "DP-1");
                            encode_wl_message(&mut reply, new_id, 4, &nb);
                            encode_wl_message(&mut reply, new_id, 2, &[]);
                        }
                        11 => {
                            output_obj_names
                                .insert(new_id, ("DP-2".to_owned(), 1920, 0, 2560, 1440));
                            rec_bg
                                .lock()
                                .unwrap()
                                .output_names
                                .insert(new_id, "DP-2".to_owned());
                            let mut nb = Vec::new();
                            encode_wl_string(&mut nb, "DP-2");
                            encode_wl_message(&mut reply, new_id, 4, &nb);
                            encode_wl_message(&mut reply, new_id, 2, &[]);
                        }
                        _ => {}
                    }
                } else if obj == xdg_mgr_id && op == 1 {
                    let xdg_id = read_wl_u32(body, 0);
                    let out_id = read_wl_u32(body, 4);
                    if let Some((name, x, y, w, h)) = output_obj_names.get(&out_id) {
                        let mut pos = Vec::new();
                        pos.extend_from_slice(&x.to_ne_bytes());
                        pos.extend_from_slice(&y.to_ne_bytes());
                        encode_wl_message(&mut reply, xdg_id, 0, &pos);
                        let mut szb = Vec::new();
                        szb.extend_from_slice(&w.to_ne_bytes());
                        szb.extend_from_slice(&h.to_ne_bytes());
                        encode_wl_message(&mut reply, xdg_id, 1, &szb);
                        let mut nb = Vec::new();
                        encode_wl_string(&mut nb, name);
                        encode_wl_message(&mut reply, xdg_id, 3, &nb);
                        encode_wl_message(&mut reply, xdg_id, 2, &[]);
                    }
                } else if obj == ptr_mgr_id && op == 2 {
                    let out_id = read_wl_u32(body, 4);
                    let ptr_id = read_wl_u32(body, 8);
                    rec_bg.lock().unwrap().output_ptrs.insert(ptr_id, out_id);
                } else {
                    let mut g = rec_bg.lock().unwrap();
                    if g.output_ptrs.contains_key(&obj) {
                        match op {
                            2 => g
                                .buttons
                                .push((obj, read_wl_u32(body, 4), read_wl_u32(body, 8))),
                            7 => {
                                // axis_discrete(time, axis, value, discrete)
                                let axis = read_wl_u32(body, 4);
                                let disc = read_wl_u32(body, 12) as i32;
                                g.axis_discretes.push((axis, disc));
                            }
                            _ => {}
                        }
                    }
                }
            }
            if cursor > 0 {
                buf.drain(0..cursor);
            }
            if !reply.is_empty() && server_sock.write_all(&reply).is_err() {
                break;
            }
        }
    });

    {
        let mut backend = WaylandVirtualInputBackend::from_socket(client_sock).unwrap();
        // 1) Duplicate press & orphan release are idempotently ignored.
        backend.motion_absolute("DP-2", 0.5, 0.5).unwrap();
        backend.pointer_button(BTN_LEFT, true).unwrap();
        backend.pointer_button(BTN_LEFT, true).unwrap();
        backend.pointer_button(BTN_MIDDLE, false).unwrap();

        // 2) Hot-unplug DP-2 -> update_displays flushes orphaned BTN_LEFT release on DP-2;
        //    subsequent late Release of BTN_LEFT must be idempotently skipped (never sent to DP-1).
        unplug_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(40));
        backend.update_displays(&[DisplayTargetGeometry {
            display_id: "phys_0".to_owned(),
            connector_name: "DP-1".to_owned(),
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        }]);
        backend.motion_absolute("DP-1", 0.5, 0.5).unwrap();
        backend.pointer_button(BTN_LEFT, false).unwrap();

        // 3) Fractional scroll accumulator: 0.5 + 0.5 -> 1 vertical discrete step (-1);
        //    direction reversal clears remainder so 0.5 then -0.5 + -0.5 -> +1 step.
        backend.pointer_scroll(0.0, 0.5).unwrap();
        backend.pointer_scroll(0.0, 0.5).unwrap();
        backend.pointer_scroll(0.0, 0.5).unwrap();
        backend.pointer_scroll(0.0, -0.5).unwrap();
        backend.pointer_scroll(0.0, -0.5).unwrap();
    }
    srv.join().unwrap();

    let r = rec.lock().unwrap();
    let dp1_ptr = *r
        .output_ptrs
        .iter()
        .find(|&(_, out_id)| r.output_names.get(out_id).map(String::as_str) == Some("DP-1"))
        .expect("DP-1 pointer")
        .0;
    let dp2_ptr = *r
        .output_ptrs
        .iter()
        .find(|&(_, out_id)| r.output_names.get(out_id).map(String::as_str) == Some("DP-2"))
        .expect("DP-2 pointer")
        .0;
    assert_eq!(
        r.buttons
            .iter()
            .filter(|&&(p, b, s)| p == dp2_ptr && b == BTN_LEFT && s == 1)
            .count(),
        1,
        "duplicate Pressed must be idempotently deduplicated: {:?}",
        r.buttons
    );
    assert_eq!(
        r.buttons
            .iter()
            .filter(|&&(p, b, s)| p == dp2_ptr && b == BTN_LEFT && s == 0)
            .count(),
        1,
        "hot-unplugged DP-2 must flush orphaned BTN_LEFT release: {:?}",
        r.buttons
    );
    assert!(
        !r.buttons.iter().any(|&(p, _, _)| p == dp1_ptr),
        "DP-1 must NOT receive orphan BTN_LEFT release after DP-2 hot-unplug: {:?}",
        r.buttons
    );
    assert!(
        !r.buttons.iter().any(|&(_, b, _)| b == BTN_MIDDLE),
        "unpressed BTN_MIDDLE release must be skipped: {:?}",
        r.buttons
    );
    assert_eq!(
        r.axis_discretes,
        vec![(0, -1), (0, 1)],
        "fractional scroll accumulator must emit (-1) then (+1) across reversal"
    );
}

#[test]
fn desktop_input_queue_preserves_abs_rel_display_order_and_drops_stale_presses_keeping_releases() {
    #[derive(Clone, Debug, PartialEq)]
    enum Ev {
        Displays(usize),
        Abs(String, i32, i32),
        Rel(i32, i32),
        Btn(u32, bool),
        Key(u16, bool),
        ReleaseAll,
    }

    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(Some(gate_rx)));
    let log = Arc::new(Mutex::new(Vec::<Ev>::new()));

    struct BlockingMock {
        gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
        log: Arc<Mutex<Vec<Ev>>>,
    }
    impl DesktopInputBackend for BlockingMock {
        fn tier(&self) -> DesktopInputTier {
            DesktopInputTier::Custom
        }
        fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
            if let Some(rx) = self.gate_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(3));
            }
            self.log.lock().unwrap().push(Ev::Displays(displays.len()));
        }
        fn motion_absolute(&mut self, id: &str, x: f32, y: f32) -> Result<(), String> {
            self.log.lock().unwrap().push(Ev::Abs(
                id.to_owned(),
                (x * 100.0).round() as i32,
                (y * 100.0).round() as i32,
            ));
            Ok(())
        }
        fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
            self.log
                .lock()
                .unwrap()
                .push(Ev::Rel(dx.round() as i32, dy.round() as i32));
            Ok(())
        }
        fn pointer_button(&mut self, btn: u32, pressed: bool) -> Result<(), String> {
            self.log.lock().unwrap().push(Ev::Btn(btn, pressed));
            Ok(())
        }
        fn pointer_scroll(&mut self, _: f32, _: f32) -> Result<(), String> {
            Ok(())
        }
        fn key(&mut self, k: u16, pressed: bool) -> Result<(), String> {
            self.log.lock().unwrap().push(Ev::Key(k, pressed));
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), String> {
            self.log.lock().unwrap().push(Ev::ReleaseAll);
            Ok(())
        }
    }

    // Part A: MotionAbsolute -> MotionRelative -> UpdateDisplays order preserved strictly.
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let l = Arc::new(Mutex::new(Vec::new()));
        let mut inj = DesktopInputInjector::with_backend(Box::new(BlockingMock {
            gate_rx: Arc::new(Mutex::new(Some(rx))),
            log: Arc::clone(&l),
        }));
        // Block worker on initial UpdateDisplays(1)
        inj.update_displays(vec![DisplayTargetGeometry {
            display_id: "DP-1".to_owned(),
            connector_name: "DP-1".to_owned(),
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        }]);
        thread::sleep(Duration::from_millis(30));
        // Enqueue droppable MotionAbsolute, then droppable MotionRelative, then UpdateDisplays(2).
        inj.handle_motion_event(&MotionEvent {
            display_id: "DP-1".to_owned(),
            action: MOTION_ACTION_HOVER_MOVE,
            norm_x: 0.25,
            norm_y: 0.75,
            axis_type: 0,
            axis_value: 0,
            hmd_timestamp_ms: 0,
            source_or_tool_type: 0,
        });
        inj.handle_input_device_event(&InputDeviceEvent::mouse_move_relative(10.0, -5.0));
        inj.update_displays(vec![
            DisplayTargetGeometry {
                display_id: "DP-1".to_owned(),
                connector_name: "DP-1".to_owned(),
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "DP-2".to_owned(),
                connector_name: "DP-2".to_owned(),
                origin_x: 1920,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
        ]);
        tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while l.lock().unwrap().len() < 4 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        inj.shutdown();
        let evs = l.lock().unwrap();
        let idx_abs = evs
            .iter()
            .position(|e| *e == Ev::Abs("DP-1".to_owned(), 25, 75))
            .expect("MotionAbsolute must NOT be overwritten by following MotionRelative");
        let idx_rel = evs
            .iter()
            .position(|e| *e == Ev::Rel(10, -5))
            .expect("MotionRelative must arrive");
        let idx_upd2 = evs
            .iter()
            .position(|e| *e == Ev::Displays(2))
            .expect("UpdateDisplays(2) must arrive");
        assert!(
            idx_abs < idx_rel && idx_rel < idx_upd2,
            "expected Abs < Rel < UpdateDisplays(2), got {:?}",
            *evs
        );
    }

    // Part B: Stale presses & motion queued during a blocking prompt (>120ms) are dropped,
    // while releases, ReleaseAll, and UpdateDisplays are ALWAYS preserved!
    let mut inj = DesktopInputInjector::with_backend_and_stale_timeout(
        Box::new(BlockingMock {
            gate_rx,
            log: Arc::clone(&log),
        }),
        Duration::from_millis(120),
    );
    inj.update_displays(vec![DisplayTargetGeometry {
        display_id: "DP-1".to_owned(),
        connector_name: "DP-1".to_owned(),
        origin_x: 0,
        origin_y: 0,
        width: 1920,
        height: 1080,
    }]);
    thread::sleep(Duration::from_millis(25));
    // Queue events while worker is blocked simulating a Portal prompt:
    inj.handle_input_device_event(&InputDeviceEvent::mouse_button(1, true));
    inj.handle_input_device_event(&InputDeviceEvent::keyboard_uinput(KEY_A, true));
    inj.handle_input_device_event(&InputDeviceEvent::mouse_button(1, false));
    inj.handle_input_device_event(&InputDeviceEvent::keyboard_uinput(KEY_A, false));
    inj.release_all_pressed();
    // Wait past the 120ms stale threshold before releasing the simulated prompt gate:
    thread::sleep(Duration::from_millis(180));
    gate_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !log.lock().unwrap().contains(&Ev::ReleaseAll) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    inj.shutdown();

    let evs = log.lock().unwrap();
    assert!(
        !evs.contains(&Ev::Btn(BTN_LEFT, true)),
        "stale button press queued during blocking prompt must be discarded: {:?}",
        *evs
    );
    assert!(
        !evs.contains(&Ev::Key(KEY_A, true)),
        "stale key press queued during blocking prompt must be discarded: {:?}",
        *evs
    );
    assert!(
        evs.contains(&Ev::Btn(BTN_LEFT, false)),
        "button release MUST always be preserved even when old: {:?}",
        *evs
    );
    assert!(
        evs.contains(&Ev::Key(KEY_A, false)),
        "key release MUST always be preserved even when old: {:?}",
        *evs
    );
    assert!(
        evs.contains(&Ev::ReleaseAll),
        "ReleaseAll MUST always be preserved: {:?}",
        *evs
    );
}

#[tokio::test]
async fn shell_button_never_injects_clicks_and_release_all_fires_on_region_leave_hover_exit_and_pch_activate()
 {
    use pico_agent::host_input_capture::{CustomHostCaptureBackend, HostInputCapture};

    let log = Arc::new(Mutex::new(Vec::<MockInputEvent>::new()));
    let shm = Arc::new(TrackingShmWriter::create("stage-a-shell-release-test").unwrap());
    let (mut core, _rx) = DaemonCore::new(shm);
    core.set_desktop_input_injector(DesktopInputInjector::with_backend(Box::new(
        RecordingInputBackend {
            log: Arc::clone(&log),
        },
    )));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer_fut = tokio::net::TcpStream::connect(addr);
    let (srv_res, cli_res) = tokio::join!(listener.accept(), peer_fut);
    let (srv_stream, peer_addr) = srv_res.unwrap();
    let _peer_stream = cli_res.unwrap();

    let (inbound_tx, _inbound_rx) = mpsc::channel(16);
    let conn_id = core.allocate_conn_id();
    let handle = attach_tcp_stream(
        conn_id,
        srv_stream,
        peer_addr,
        generate_prc1_token(),
        false,
        Duration::from_secs(60),
        inbound_tx,
    );
    core.attach_new_transport(handle);
    core.channel_table.register_switch_control(1, &[]).unwrap();

    let grant = core.media_gate.grant();
    let mut session = AuthorizedSession::new(
        "PICO Space Pro".to_owned(),
        "127.0.0.1".to_owned(),
        grant,
        Arc::clone(&core.shm_writer),
    );
    session.physical_displays = vec![PhysicalDisplayInfo {
        display_id: "359063537".to_owned(),
        connector_name: "DP-1".to_owned(),
        display_name: "Test Display".to_owned(),
        origin_x: 0,
        origin_y: 0,
        native_width: 1920,
        native_height: 1080,
        logical_width: 1920,
        logical_height: 1080,
        stream_width: 1920,
        stream_height: 1080,
        refresh_hz: 60,
        rotation_clockwise_degree: 0,
        main_display: true,
        modes: Vec::new(),
    }];
    session.video_streaming_active = true;
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    let send_ch1 = |core: &mut DaemonCore, ev: AuthCh1Event| {
        let mux = encode_ch1_mux_frame(1, &Ch1EventEnvelope::Auth(ev)).unwrap();
        let mut bm = BytesMut::from(mux.as_ref());
        let frame = try_decode_mux_frame(&mut bm).unwrap().unwrap();
        core.handle_transport_event(TransportInboundEvent::Frame { conn_id, frame });
    };

    // 1) XRShellInputButtonEvent (source_type=99 enter/leave, source_type=2 controller button)
    //    must NEVER inject BTN_LEFT or BTN_RIGHT into desktop virtual pointer.
    send_ch1(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 100,
            source_type: XR_SHELL_SOURCE_DISPLAY_REGION,
            button_id: 0,
            active: true,
        }),
    );
    send_ch1(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 110,
            source_type: XR_SHELL_SOURCE_CONTROLLER_BUTTON,
            button_id: 10_004,
            active: true,
        }),
    );
    send_ch1(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 120,
            source_type: XR_SHELL_SOURCE_CONTROLLER_BUTTON,
            button_id: 10_004,
            active: false,
        }),
    );
    // Sentinel keyboard event to ensure worker thread drained all preceding commands.
    send_ch1(
        &mut core,
        AuthCh1Event::InputDevice(InputDeviceEvent::keyboard_uinput(KEY_A, true)),
    );
    wait_for_log_condition(&log, |evs| evs.contains(&MockInputEvent::Key(KEY_A, true)));
    {
        let evs = log.lock().unwrap();
        assert!(
            !evs.iter()
                .any(|e| matches!(e, MockInputEvent::Button(BTN_LEFT | BTN_RIGHT, _))),
            "XRShellInputButtonEvent MUST NEVER inject BTN_LEFT/BTN_RIGHT: {evs:?}"
        );
    }

    // 2) Guard #1: XRShellInputButtonEvent { source_type: 99, active: false } triggers ReleaseAll.
    let release_count_0 = log
        .lock()
        .unwrap()
        .iter()
        .filter(|e| **e == MockInputEvent::ReleaseAll)
        .count();
    send_ch1(
        &mut core,
        AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
            sample_time_ms: 130,
            source_type: XR_SHELL_SOURCE_DISPLAY_REGION,
            button_id: 0,
            active: false,
        }),
    );
    wait_for_log_condition(&log, |evs| {
        evs.iter()
            .filter(|e| **e == MockInputEvent::ReleaseAll)
            .count()
            > release_count_0
    });

    // 3) Guard #2: MotionEvent { action: MOTION_ACTION_HOVER_EXIT } triggers ReleaseAll.
    let release_count_1 = log
        .lock()
        .unwrap()
        .iter()
        .filter(|e| **e == MockInputEvent::ReleaseAll)
        .count();
    send_ch1(
        &mut core,
        AuthCh1Event::Motion(MotionEvent {
            hmd_timestamp_ms: 140,
            display_id: "359063537".to_owned(),
            source_or_tool_type: 7,
            action: MOTION_ACTION_HOVER_EXIT,
            norm_x: 0.5,
            norm_y: 0.5,
            axis_type: 0,
            axis_value: 0,
        }),
    );
    wait_for_log_condition(&log, |evs| {
        evs.iter()
            .filter(|e| **e == MockInputEvent::ReleaseAll)
            .count()
            > release_count_1
    });

    // 4) Guard #3: Entering PC-to-HMD (PCH) State B triggers ReleaseAll.
    struct ImmediateActivateBackend;
    impl CustomHostCaptureBackend for ImmediateActivateBackend {}
    let (cap_tx, cap_rx) = std::sync::mpsc::channel();
    let capture =
        HostInputCapture::spawn_custom(Box::new(ImmediateActivateBackend), Arc::new(cap_tx))
            .unwrap();
    core.set_host_input_capture(Some(capture));
    if let Ok(ready_ev) = cap_rx.recv_timeout(Duration::from_secs(1)) {
        core.handle_host_input_capture_event(ready_ev);
    }
    let release_count_2 = log
        .lock()
        .unwrap()
        .iter()
        .filter(|e| **e == MockInputEvent::ReleaseAll)
        .count();
    send_ch1(
        &mut core,
        AuthCh1Event::PchActive(pico_protocol::messages::PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    wait_for_log_condition(&log, |evs| {
        evs.iter()
            .filter(|e| **e == MockInputEvent::ReleaseAll)
            .count()
            > release_count_2
    });
}

#[test]
fn multimonitor_9digit_display_id_index_fallback_hits_secondary_on_wayland_and_eis() {
    // Part 1: Wayland virtual pointer v2 with two unnamed wl_outputs (no connector names / no xdg_output)
    let (wl_client_sock, mut wl_server_sock) = UnixStream::pair().expect("UnixStream::pair");
    #[derive(Default)]
    struct UnnamedDualWlRec {
        output_id_by_global: HashMap<u32, u32>, // global_name -> output_obj_id
        ptr_output_id: HashMap<u32, u32>,       // ptr_obj_id -> output_obj_id
        abs_targets: Vec<u32>,                  // output_obj_id per motion_absolute
    }
    let wl_rec = Arc::new(Mutex::new(UnnamedDualWlRec::default()));
    let wl_rec_bg = Arc::clone(&wl_rec);

    let wl_srv = thread::spawn(move || {
        let _ = wl_server_sock.set_read_timeout(Some(Duration::from_millis(50)));
        let mut buf = Vec::new();
        let mut fds = Vec::new();
        let mut registry_id = 0u32;
        let mut ptr_mgr_id = 0u32;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if !recv_wl_chunk_with_fds(&wl_server_sock, &mut buf, &mut fds) {
                break;
            }
            let mut cursor = 0usize;
            let mut reply = Vec::new();
            while buf.len() - cursor >= 8 {
                let obj = read_wl_u32(&buf, cursor);
                let word = read_wl_u32(&buf, cursor + 4);
                let op = (word & 0xffff) as u16;
                let sz = (word >> 16) as usize;
                if sz < 8 || buf.len() - cursor < sz {
                    break;
                }
                let body = &buf[cursor + 8..cursor + sz];
                cursor += sz;
                if obj == 1 {
                    if op == 0 {
                        let cb = read_wl_u32(body, 0);
                        encode_wl_message(&mut reply, cb, 0, &0u32.to_ne_bytes());
                        encode_wl_message(&mut reply, 1, 1, &cb.to_ne_bytes());
                    } else if op == 1 {
                        registry_id = read_wl_u32(body, 0);
                        for (name, iface, ver) in [
                            (1u32, "wl_seat", 7u32),
                            (2, "zwlr_virtual_pointer_manager_v1", 2),
                            (10, "wl_output", 4),
                            (11, "wl_output", 4),
                        ] {
                            let mut g = Vec::new();
                            g.extend_from_slice(&name.to_ne_bytes());
                            encode_wl_string(&mut g, iface);
                            g.extend_from_slice(&ver.to_ne_bytes());
                            encode_wl_message(&mut reply, registry_id, 0, &g);
                        }
                    }
                } else if obj == registry_id && op == 0 {
                    let name = read_wl_u32(body, 0);
                    let slen = read_wl_u32(body, 4) as usize;
                    let padded = (slen + 3) & !3;
                    let new_id = read_wl_u32(body, 8 + padded + 4);
                    match name {
                        2 => ptr_mgr_id = new_id,
                        10 | 11 => {
                            wl_rec_bg
                                .lock()
                                .unwrap()
                                .output_id_by_global
                                .insert(name, new_id);
                            // Deliberately omit wl_output::name and xdg_output so only index fallback applies.
                            encode_wl_message(&mut reply, new_id, 2, &[]);
                        }
                        _ => {}
                    }
                } else if obj == ptr_mgr_id && op == 2 {
                    let out_id = read_wl_u32(body, 4);
                    let ptr_id = read_wl_u32(body, 8);
                    wl_rec_bg
                        .lock()
                        .unwrap()
                        .ptr_output_id
                        .insert(ptr_id, out_id);
                } else if op == 1 {
                    let mut g = wl_rec_bg.lock().unwrap();
                    if let Some(&out_id) = g.ptr_output_id.get(&obj) {
                        g.abs_targets.push(out_id);
                    }
                }
            }
            if cursor > 0 {
                buf.drain(..cursor);
            }
            if !reply.is_empty() && wl_server_sock.write_all(&reply).is_err() {
                break;
            }
        }
    });

    {
        let mut wl_backend = WaylandVirtualInputBackend::from_socket(wl_client_sock).unwrap();
        wl_backend.update_displays(&[
            DisplayTargetGeometry {
                display_id: "100000001".to_owned(),
                connector_name: String::new(),
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "200000002".to_owned(),
                connector_name: String::new(),
                origin_x: 1920,
                origin_y: 0,
                width: 2560,
                height: 1440,
            },
        ]);
        wl_backend.motion_absolute("200000002", 0.5, 0.5).unwrap();
        wl_backend.motion_absolute("100000001", 0.25, 0.25).unwrap();
    }
    wl_srv.join().unwrap();

    {
        let g = wl_rec.lock().unwrap();
        let out0 = *g
            .output_id_by_global
            .get(&10)
            .expect("output global 10 bound");
        let out1 = *g
            .output_id_by_global
            .get(&11)
            .expect("output global 11 bound");
        assert_eq!(
            g.abs_targets,
            vec![out1, out0],
            "9-digit display_id must fall back to displays index on unnamed Wayland outputs"
        );
    }

    // Part 2: EIS multi-region without mapping_id and with unmatched origins
    let (eis_client_sock, eis_server_sock) = UnixStream::pair().unwrap();
    eis_server_sock.set_nonblocking(true).unwrap();
    let eis_motion_abs = Arc::new(Mutex::new(Vec::<(f32, f32)>::new()));
    let eis_motion_abs_bg = Arc::clone(&eis_motion_abs);

    let eis_srv = thread::spawn(move || {
        let ctx = eis::Context::new(eis_server_sock).unwrap();
        let mut handshaker = EisHandshaker::new(&ctx, 1);
        let mut resp = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while resp.is_none() && Instant::now() < deadline {
            match ctx.read() {
                Ok(0) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => return,
            }
            while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                if let Ok(Some(r)) = handshaker.handle_request(req) {
                    resp = Some(r);
                    break;
                }
            }
        }
        let Some(resp) = resp else {
            return;
        };
        let seat = resp.connection.seat(1);
        seat.name("default");
        seat.capability(1 << 1, "ei_pointer_absolute");
        seat.done();
        let _ = ctx.flush();

        let mut created = false;
        let mut _held_objects: Vec<Box<dyn std::any::Any>> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match ctx.read() {
                Ok(0) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            }
            while let Some(PendingRequestResult::Request(req)) = ctx.pending_request() {
                match req {
                    eis::Request::Seat(_, eis::seat::Request::Bind { .. }) if !created => {
                        created = true;
                        let dev = seat.device(1);
                        dev.name("unnamed-multi-abs");
                        dev.device_type(eis::device::DeviceType::Virtual);
                        // Neither region sets mapping_id nor matches DisplayTargetGeometry origins
                        dev.region(0, 0, 1000, 1000, 1.0);
                        dev.region(3000, 500, 2000, 1000, 1.0);
                        let p_abs: eis::PointerAbsolute = dev.interface(1);
                        dev.done();
                        dev.resumed(2);
                        let _ = ctx.flush();
                        _held_objects.push(Box::new((dev, p_abs)));
                    }
                    eis::Request::PointerAbsolute(
                        _,
                        eis::pointer_absolute::Request::MotionAbsolute { x, y },
                    ) => {
                        eis_motion_abs_bg.lock().unwrap().push((x, y));
                    }
                    _ => {}
                }
            }
        }
    });

    {
        let mut client = EiInputClient::from_stream(eis_client_sock, "eis-index-fallback").unwrap();
        client.update_displays(&[
            DisplayTargetGeometry {
                display_id: "100000001".to_owned(),
                connector_name: String::new(),
                origin_x: 100,
                origin_y: 100,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "200000002".to_owned(),
                connector_name: String::new(),
                origin_x: 2020,
                origin_y: 100,
                width: 2560,
                height: 1440,
            },
        ]);
        client.motion_absolute("200000002", 0.5, 0.5).unwrap();
    }
    eis_srv.join().unwrap();

    let got = eis_motion_abs.lock().unwrap();
    assert_eq!(got.len(), 1, "expected 1 EIS abs motion, got {:?}", *got);
    assert!(
        (got[0].0 - 4000.0).abs() < 1.0 && (got[0].1 - 1000.0).abs() < 1.0,
        "9-digit display_id must select Region 1 (3000 + 0.5*2000 = 4000, 500 + 0.5*1000 = 1000), got {:?}",
        got[0]
    );
}
