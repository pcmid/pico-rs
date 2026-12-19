use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pico_agent::capabilities::probe_sway_virtual_output_ipc_socket;
use pico_agent::runtime::start_agent_runtime;
use pico_agent::virtual_display::{
    SwayVirtualOutputProvider, VirtualDisplayError, VirtualOutputCreateRequest,
    VirtualOutputProvider, validate_sway_headless_name,
};
use pico_ipc::control::{DesktopPortalCapabilities, HostCapabilities};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, CloseDisplayRequest, DisplayResolution, SetDisplayResolutionRequest,
};

use crate::harness::*;

// =============================================================================
// 2. Sway `$SWAYSOCK` binary `i3-ipc` mock server: GET_OUTPUTS diff, unplug & legacy fallback
// =============================================================================

#[derive(Default)]
struct MockSwayState {
    outputs: BTreeMap<String, (i32, i32, u32, u32, bool)>,
    commands: Vec<String>,
    next_headless_id: u32,
    reject_unplug: bool,
}

struct MockSwayServer {
    socket_path: PathBuf,
    state: Arc<Mutex<MockSwayState>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockSwayServer {
    fn start(dir: &Path) -> Self {
        let socket_path = dir.join("sway-ipc.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let state = Arc::new(Mutex::new(MockSwayState {
            outputs: BTreeMap::from([
                ("DP-1".to_owned(), (0, 0, 3840, 2160, true)),
                // Pre-existing user HEADLESS-1 that pico-rs MUST NEVER touch!
                ("HEADLESS-1".to_owned(), (3840, 0, 1920, 1080, true)),
            ]),
            commands: Vec::new(),
            next_headless_id: 2,
            reject_unplug: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let st_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        let _ = conn.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut hdr = [0u8; 14];
                        if conn.read_exact(&mut hdr).is_err() || &hdr[..6] != b"i3-ipc" {
                            continue;
                        }
                        let len = u32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
                        let msg_type = u32::from_le_bytes([hdr[10], hdr[11], hdr[12], hdr[13]]);
                        let mut payload = vec![0u8; len];
                        if len > 0 && conn.read_exact(&mut payload).is_err() {
                            continue;
                        }

                        let reply_json = match msg_type {
                            // GET_VERSION
                            7 => serde_json::json!({
                                "variant": "sway",
                                "human_readable": "1.10"
                            })
                            .to_string(),
                            // GET_OUTPUTS
                            3 => {
                                let guard = st_bg.lock().unwrap();
                                let arr: Vec<serde_json::Value> = guard
                                    .outputs
                                    .iter()
                                    .map(|(name, &(x, y, w, h, active))| {
                                        serde_json::json!({
                                            "name": name,
                                            "active": active,
                                            "rect": { "x": x, "y": y, "width": w, "height": h }
                                        })
                                    })
                                    .collect();
                                serde_json::to_string(&arr).unwrap()
                            }
                            // RUN_COMMAND
                            0 => {
                                let cmd = String::from_utf8_lossy(&payload).trim().to_owned();
                                let mut guard = st_bg.lock().unwrap();
                                guard.commands.push(cmd.clone());
                                if cmd == "create_output" {
                                    let idx = guard.next_headless_id;
                                    guard.next_headless_id += 1;
                                    let name = format!("HEADLESS-{idx}");
                                    let next_x = guard
                                        .outputs
                                        .values()
                                        .map(|(x, _, w, _, _)| x + (*w as i32))
                                        .max()
                                        .unwrap_or(0);
                                    guard.outputs.insert(name, (next_x, 0, 1280, 720, true));
                                    r#"[{"success":true}]"#.to_owned()
                                } else if let Some(rest) = cmd.strip_prefix("output ") {
                                    let mut parts = rest.split_whitespace();
                                    let name = parts.next().unwrap_or("");
                                    let action = parts.next().unwrap_or("");
                                    if action == "resolution" {
                                        let mode = parts.next().unwrap_or("2560x1440@60Hz");
                                        let wh = mode.split('@').next().unwrap_or(mode);
                                        let (ws, hs) =
                                            wh.split_once('x').unwrap_or(("2560", "1440"));
                                        let w = ws.parse::<u32>().unwrap_or(2560);
                                        let h = hs.parse::<u32>().unwrap_or(1440);
                                        if let Some(entry) = guard.outputs.get_mut(name) {
                                            entry.2 = w;
                                            entry.3 = h;
                                            entry.4 = true;
                                            r#"[{"success":true}]"#.to_owned()
                                        } else {
                                            r#"[{"success":false,"error":"output not found"}]"#
                                                .to_owned()
                                        }
                                    } else if action == "unplug" {
                                        if guard.reject_unplug {
                                            r#"[{"success":false,"error":"Unknown command unplug"}]"#
                                                .to_owned()
                                        } else {
                                            guard.outputs.remove(name);
                                            r#"[{"success":true}]"#.to_owned()
                                        }
                                    } else if action == "disable" {
                                        if let Some(entry) = guard.outputs.get_mut(name) {
                                            entry.4 = false;
                                            r#"[{"success":true}]"#.to_owned()
                                        } else {
                                            r#"[{"success":false,"error":"output not found"}]"#
                                                .to_owned()
                                        }
                                    } else {
                                        r#"[{"success":false,"error":"unsupported output subcommand"}]"#
                                            .to_owned()
                                    }
                                } else {
                                    r#"[{"success":false,"error":"unknown command"}]"#.to_owned()
                                }
                            }
                            _ => "{}".to_owned(),
                        };

                        let reply_bytes = reply_json.as_bytes();
                        let mut frame = Vec::with_capacity(14 + reply_bytes.len());
                        frame.extend_from_slice(b"i3-ipc");
                        frame.extend_from_slice(&(reply_bytes.len() as u32).to_le_bytes());
                        frame.extend_from_slice(&msg_type.to_le_bytes());
                        frame.extend_from_slice(reply_bytes);
                        let _ = conn.write_all(&frame);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            socket_path,
            state,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockSwayServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sway_mock_i3_ipc_diff_headless_resize_unplug_disable_fallback_and_protect_existing() {
    assert!(validate_sway_headless_name("HEADLESS-2").is_ok());
    assert!(validate_sway_headless_name("DP-1").is_err());
    assert!(validate_sway_headless_name("HEADLESS-1; exec evil").is_err());

    let tmp = tempfile::tempdir().unwrap();
    let sway = MockSwayServer::start(tmp.path());
    assert!(probe_sway_virtual_output_ipc_socket(&sway.socket_path));

    let waiter = Arc::new(InstantWaylandWaiter {
        origin_x: 5760,
        origin_y: 0,
        width: 2560,
        height: 1440,
        refresh_hz: 90,
        fail: false,
    });
    let sway_provider = Arc::new(SwayVirtualOutputProvider::with_socket(
        sway.socket_path.clone(),
        waiter,
    ));

    let input_updates = Arc::new(Mutex::new(Vec::new()));
    let mut cfg = base_isolated_config(&tmp, "sway");
    cfg.host_capabilities_override = Some(HostCapabilities {
        desktop_portal: DesktopPortalCapabilities {
            compositor_virtual_output_ipc: true,
            wayland_wlr_screencopy: true,
            wayland_virtual_pointer: true,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    });
    cfg.virtual_display_provider =
        Some(Arc::clone(&sway_provider) as Arc<dyn VirtualOutputProvider>);
    cfg.desktop_input_backend = Some(Box::new(RecordingDesktopInputBackend {
        displays_updates: Arc::clone(&input_updates),
        abs_motions: Arc::new(Mutex::new(Vec::new())),
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

    // 1) AddVirtualDisplayRequest -> diff finds HEADLESS-2 (skipping pre-existing HEADLESS-1!)
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "sway-add-0".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    let vdisp_id = match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
            let info = r.display_info.unwrap();
            assert_eq!(info.display_name, "PICODisplay0");
            info.display_id
        }
        other => panic!("expected AddVirtualDisplayResponse, got {other:?}"),
    };
    let _ = hmd.recv_ch1().await; // UpdateDisplay(add=true)

    {
        let st = sway.state.lock().unwrap();
        assert!(st.outputs.contains_key("HEADLESS-1"));
        assert!(st.outputs.contains_key("HEADLESS-2"));
        assert!(
            st.commands
                .iter()
                .any(|c| c == "output HEADLESS-2 resolution 2560x1440@90Hz enable")
        );
    }

    // Input topology maps vdisp_id to Sway's real wl_output name "HEADLESS-2"
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if input_updates.lock().unwrap().iter().any(|list| {
                list.iter()
                    .any(|d| d.display_id == vdisp_id && d.connector_name == "HEADLESS-2")
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("input topology must bind vdisp_id to HEADLESS-2");

    // 2) SetDisplayResolutionRequest -> output HEADLESS-2 resolution 3840x2160@90Hz
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "sway-res-0".to_owned(),
            display_id: vdisp_id.clone(),
            resolution: Some(DisplayResolution {
                width: 3840.0,
                height: 2160.0,
                scale: 1.0,
            }),
        }),
    ))
    .await;
    let _ = hmd.recv_ch1().await;
    let _ = hmd.recv_ch1().await;
    assert!(
        sway.state
            .lock()
            .unwrap()
            .commands
            .iter()
            .any(|c| c == "output HEADLESS-2 resolution 3840x2160@90Hz")
    );

    // 3) CloseDisplayRequest -> output HEADLESS-2 unplug; HEADLESS-1 and DP-1 completely untouched!
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(
        CloseDisplayRequest {
            request_id: "sway-close-0".to_owned(),
            display_id: vec![vdisp_id.clone()],
        },
    )))
    .await;
    let _ = hmd.recv_ch1().await;
    let _ = hmd.recv_ch1().await;
    {
        let st = sway.state.lock().unwrap();
        assert!(!st.outputs.contains_key("HEADLESS-2"));
        assert!(st.outputs.contains_key("HEADLESS-1"));
        assert!(st.outputs.contains_key("DP-1"));
        assert!(st.commands.iter().any(|c| c == "output HEADLESS-2 unplug"));
        assert!(!st.commands.iter().any(|c| c.contains("HEADLESS-1")));
        assert!(!st.commands.iter().any(|c| c.contains("DP-1")));
    }

    // Refuse destroying pre-existing non-owned HEADLESS-1
    assert!(matches!(
        sway_provider.destroy_output("HEADLESS-1"),
        Err(VirtualDisplayError::NotFound(_))
    ));
    assert!(
        sway.state
            .lock()
            .unwrap()
            .outputs
            .contains_key("HEADLESS-1")
    );

    agent.shutdown().await;

    // 4) Legacy Sway without `unplug` falls back to `disable` on destroy & Drop
    {
        sway.state.lock().unwrap().reject_unplug = true;
        let legacy_sway = SwayVirtualOutputProvider::with_socket(
            sway.socket_path.clone(),
            Arc::new(InstantWaylandWaiter {
                origin_x: 5760,
                origin_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                fail: false,
            }),
        );
        let created = legacy_sway
            .create_output(&VirtualOutputCreateRequest {
                requested_name: "PICODisplay0".to_owned(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                origin_x: 5760,
                origin_y: 0,
            })
            .unwrap();
        assert_eq!(created.output_name, "HEADLESS-3");
        drop(legacy_sway);
        let st = sway.state.lock().unwrap();
        assert!(st.commands.iter().any(|c| c == "output HEADLESS-3 unplug"));
        assert!(st.commands.iter().any(|c| c == "output HEADLESS-3 disable"));
        assert!(!st.outputs["HEADLESS-3"].4, "HEADLESS-3 must be disabled");
        assert!(
            st.outputs["HEADLESS-1"].4,
            "pre-existing HEADLESS-1 must remain active"
        );
    }
}
