use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::thread;
use std::time::Duration;

use pico_agent::capabilities::{
    encode_wl_message, encode_wl_string, probe_host_capabilities,
    probe_hyprland_virtual_output_ipc_socket, probe_niri_virtual_output_ipc_socket,
    probe_sway_virtual_output_ipc_socket, probe_uinput_writable_at, probe_wayland_socket,
};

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
