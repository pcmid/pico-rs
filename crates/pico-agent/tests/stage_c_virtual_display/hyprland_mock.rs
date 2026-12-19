use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pico_agent::capabilities::probe_hyprland_virtual_output_ipc_socket;
use pico_agent::runtime::start_agent_runtime;
use pico_agent::virtual_display::{
    HyprlandVirtualOutputProvider, VirtualDisplayBackendKind, VirtualDisplayError,
    VirtualOutputCreateRequest, VirtualOutputProvider, validate_hyprland_output_name,
};
use pico_ipc::control::{DesktopPortalCapabilities, HostCapabilities};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, CloseDisplayRequest, DisplayResolution, MOTION_ACTION_HOVER_MOVE,
    MotionEvent, SetDisplayResolutionRequest,
};

use crate::harness::*;

// =============================================================================
// 1. Hyprland `.socket.sock` mock server: full lifecycle, disconnect/Drop cleanup & rollback
// =============================================================================

#[derive(Default)]
struct MockHyprlandState {
    monitors: BTreeMap<String, (i32, i32, u32, u32, u32)>,
    commands: Vec<String>,
    fail_keyword_monitor: bool,
}

struct MockHyprlandServer {
    socket_path: PathBuf,
    state: Arc<Mutex<MockHyprlandState>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockHyprlandServer {
    fn start(dir: &Path) -> Self {
        let socket_path = dir.join(".socket.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(MockHyprlandState::default()));
        state
            .lock()
            .unwrap()
            .monitors
            .insert("DP-1".to_owned(), (0, 0, 3840, 2160, 60));

        let stop = Arc::new(AtomicBool::new(false));
        let st_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        let _ = conn.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut raw = Vec::new();
                        let _ = conn.read_to_end(&mut raw);
                        let cmd = String::from_utf8_lossy(&raw).trim().to_owned();
                        let reply = {
                            let mut guard = st_bg.lock().unwrap();
                            guard.commands.push(cmd.clone());
                            if cmd == "j/monitors" {
                                let arr: Vec<serde_json::Value> = guard
                                    .monitors
                                    .iter()
                                    .map(|(name, &(x, y, w, h, hz))| {
                                        serde_json::json!({
                                            "name": name,
                                            "x": x,
                                            "y": y,
                                            "width": w,
                                            "height": h,
                                            "refreshRate": hz,
                                        })
                                    })
                                    .collect();
                                serde_json::to_string(&arr).unwrap()
                            } else if let Some(name) = cmd.strip_prefix("output create headless ") {
                                let next_x = guard
                                    .monitors
                                    .values()
                                    .map(|(x, _, w, _, _)| x + (*w as i32))
                                    .max()
                                    .unwrap_or(0);
                                guard
                                    .monitors
                                    .insert(name.to_owned(), (next_x, 0, 1920, 1080, 60));
                                "ok".to_owned()
                            } else if let Some(spec) = cmd.strip_prefix("keyword monitor ") {
                                if guard.fail_keyword_monitor {
                                    "monitor mode rejected".to_owned()
                                } else {
                                    let parts: Vec<&str> = spec.split(',').collect();
                                    if parts.len() >= 2 {
                                        let name = parts[0];
                                        let mode = parts[1];
                                        let (wh, hz_s) =
                                            mode.split_once('@').unwrap_or((mode, "60"));
                                        let (ws, hs) =
                                            wh.split_once('x').unwrap_or(("2560", "1440"));
                                        let w = ws.parse::<u32>().unwrap_or(2560);
                                        let h = hs.parse::<u32>().unwrap_or(1440);
                                        let hz = hz_s.parse::<u32>().unwrap_or(60);
                                        if let Some(entry) = guard.monitors.get_mut(name) {
                                            entry.2 = w;
                                            entry.3 = h;
                                            entry.4 = hz;
                                        }
                                    }
                                    "ok".to_owned()
                                }
                            } else if let Some(name) = cmd.strip_prefix("output remove ") {
                                guard.monitors.remove(name);
                                "ok".to_owned()
                            } else {
                                format!("unknown command: {cmd}")
                            }
                        };
                        let _ = conn.write_all(reply.as_bytes());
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

impl Drop for MockHyprlandServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hyprland_mock_socket_full_lifecycle_resize_close_disconnect_drop_and_rollback() {
    // 0) Command-injection guard on output names
    assert!(validate_hyprland_output_name("PICODisplay0").is_ok());
    assert!(validate_hyprland_output_name("PICODisplay0; dispatch exec sh").is_err());
    assert!(validate_hyprland_output_name("PICODisplay0,1920x1080").is_err());
    assert!(validate_hyprland_output_name("../evil").is_err());
    assert!(validate_hyprland_output_name("123BadStart").is_err());
    assert!(validate_hyprland_output_name("").is_err());

    let tmp = tempfile::tempdir().unwrap();
    let hypr = MockHyprlandServer::start(tmp.path());
    assert!(probe_hyprland_virtual_output_ipc_socket(&hypr.socket_path));

    let waiter = Arc::new(InstantWaylandWaiter {
        origin_x: 3840,
        origin_y: 0,
        width: 2560,
        height: 1440,
        refresh_hz: 90,
        fail: false,
    });
    let hypr_provider = Arc::new(HyprlandVirtualOutputProvider::with_socket(
        hypr.socket_path.clone(),
        waiter,
    ));

    let input_updates = Arc::new(Mutex::new(Vec::new()));
    let abs_motions = Arc::new(Mutex::new(Vec::new()));
    let mut cfg = base_isolated_config(&tmp, "hypr");
    cfg.host_capabilities_override = Some(HostCapabilities {
        desktop_portal: DesktopPortalCapabilities {
            compositor_virtual_output_ipc: true,
            wayland_image_copy_capture: true,
            wayland_virtual_pointer: true,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    });
    cfg.virtual_display_provider =
        Some(Arc::clone(&hypr_provider) as Arc<dyn VirtualOutputProvider>);
    cfg.desktop_input_backend = Some(Box::new(RecordingDesktopInputBackend {
        displays_updates: Arc::clone(&input_updates),
        abs_motions: Arc::clone(&abs_motions),
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();
    let snap0 = agent.state_rx.borrow().clone();
    assert!(snap0.virtual_display.available);
    assert_eq!(
        snap0.virtual_display.backend_name.as_deref(),
        Some(VirtualDisplayBackendKind::HyprlandHeadlessIpc.label())
    );

    let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

    // 1) AddVirtualDisplayRequest -> output create headless PICODisplay0 + keyword monitor
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "hypr-add-0".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    let vdisp_id = match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
            let info = r.display_info.expect("expected DisplayInfo");
            assert_eq!(info.display_name, "PICODisplay0");
            assert_eq!(info.refresh_rate_khz, 90);
            assert_eq!(info.origin_x, 3840.0);
            let cur = info.current_resolution.unwrap();
            assert_eq!((cur.width as u32, cur.height as u32), (2560, 1440));
            info.display_id
        }
        other => panic!("expected AddVirtualDisplayResponse, got {other:?}"),
    };
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(ev)) => {
            assert!(ev.add_flag);
            assert_eq!(ev.display_info.unwrap().display_id, vdisp_id);
        }
        other => panic!("expected UpdateDisplayEvent(add=true), got {other:?}"),
    }

    {
        let st = hypr.state.lock().unwrap();
        assert!(st.monitors.contains_key("PICODisplay0"));
        assert!(
            st.commands
                .iter()
                .any(|c| c == "output create headless PICODisplay0")
        );
        assert!(
            st.commands
                .iter()
                .any(|c| c == "keyword monitor PICODisplay0,2560x1440@90,auto,1")
        );
    }

    // Verify input topology includes PICODisplay0 and MotionEvent routes to it
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::Motion(MotionEvent {
        hmd_timestamp_ms: 100,
        display_id: vdisp_id.clone(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_HOVER_MOVE,
        norm_x: 0.75,
        norm_y: 0.25,
        axis_type: 0,
        axis_value: 0,
    })))
    .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let has_topo = input_updates.lock().unwrap().iter().any(|list| {
                list.iter()
                    .any(|d| d.display_id == vdisp_id && d.connector_name == "PICODisplay0")
            });
            let has_motion = abs_motions.lock().unwrap().iter().any(|(id, x, y)| {
                id == &vdisp_id && (*x - 0.75).abs() < 0.01 && (*y - 0.25).abs() < 0.01
            });
            if has_topo && has_motion {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("DesktopInputInjector must receive virtual display topology and pointer motion");

    // 2) SetDisplayResolutionRequest -> keyword monitor PICODisplay0,3840x2160@90,auto,1
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "hypr-res-0".to_owned(),
            display_id: vdisp_id.clone(),
            resolution: Some(DisplayResolution {
                width: 3840.0,
                height: 2160.0,
                scale: 1.0,
            }),
        }),
    ))
    .await;
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
            let res = r.resolution.unwrap();
            assert_eq!((res.width as u32, res.height as u32), (3840, 2160));
        }
        other => panic!("expected SetDisplayResolutionResponse, got {other:?}"),
    }
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(ev)) => {
            let cur = ev.display_info[0].current_resolution.as_ref().unwrap();
            assert_eq!((cur.width as u32, cur.height as u32), (3840, 2160));
        }
        other => panic!("expected UpdateDisplayLayoutEvent, got {other:?}"),
    }
    assert!(
        hypr.state
            .lock()
            .unwrap()
            .commands
            .iter()
            .any(|c| c == "keyword monitor PICODisplay0,3840x2160@90,auto,1")
    );

    // 3) CloseDisplayRequest -> output remove PICODisplay0, DP-1 untouched
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(
        CloseDisplayRequest {
            request_id: "hypr-close-0".to_owned(),
            display_id: vec![vdisp_id.clone()],
        },
    )))
    .await;
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
        }
        other => panic!("expected CloseDisplayResponse, got {other:?}"),
    }
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(ev)) => {
            assert!(!ev.add_flag);
            assert_eq!(ev.display_info.unwrap().display_id, vdisp_id);
        }
        other => panic!("expected UpdateDisplayEvent(add=false), got {other:?}"),
    }
    {
        let st = hypr.state.lock().unwrap();
        assert!(!st.monitors.contains_key("PICODisplay0"));
        assert!(st.monitors.contains_key("DP-1"));
        assert!(
            st.commands
                .iter()
                .any(|c| c == "output remove PICODisplay0")
        );
        assert!(!st.commands.iter().any(|c| c == "output remove DP-1"));
    }

    // 4) Session disconnect / EOF must automatically remove active virtual output via RAII
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "hypr-add-1".to_owned(),
            frame_rate: 60,
        }),
    ))
    .await;
    let _ = hmd.recv_ch1().await;
    let _ = hmd.recv_ch1().await;
    assert!(
        hypr.state
            .lock()
            .unwrap()
            .monitors
            .contains_key("PICODisplay1")
    );

    drop(hmd);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if !hypr
                .state
                .lock()
                .unwrap()
                .monitors
                .contains_key("PICODisplay1")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("session EOF must automatically remove PICODisplay1");

    // 5) Refuse to destroy non-owned physical output
    assert!(matches!(
        hypr_provider.destroy_output("DP-1"),
        Err(VirtualDisplayError::NotFound(_))
    ));
    assert!(hypr.state.lock().unwrap().monitors.contains_key("DP-1"));

    agent.shutdown().await;

    // 6) Failure rollback on `keyword monitor` error & Wayland readiness timeout + Drop cleanup
    {
        hypr.state.lock().unwrap().fail_keyword_monitor = true;
        let rollback_provider = HyprlandVirtualOutputProvider::with_socket(
            hypr.socket_path.clone(),
            Arc::new(InstantWaylandWaiter {
                origin_x: 3840,
                origin_y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 60,
                fail: false,
            }),
        );
        let err = rollback_provider.create_output(&VirtualOutputCreateRequest {
            requested_name: "PICODisplay9".to_owned(),
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            origin_x: 3840,
            origin_y: 0,
        });
        assert!(err.is_err());
        let st = hypr.state.lock().unwrap();
        assert!(
            !st.monitors.contains_key("PICODisplay9"),
            "failed keyword monitor must roll back created headless output"
        );
        assert!(
            st.commands
                .iter()
                .any(|c| c == "output remove PICODisplay9")
        );
    }
    {
        hypr.state.lock().unwrap().fail_keyword_monitor = false;
        let timeout_provider = HyprlandVirtualOutputProvider::with_socket(
            hypr.socket_path.clone(),
            Arc::new(InstantWaylandWaiter {
                origin_x: 3840,
                origin_y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 60,
                fail: true,
            }),
        );
        let err = timeout_provider.create_output(&VirtualOutputCreateRequest {
            requested_name: "PICODisplay8".to_owned(),
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            origin_x: 3840,
            origin_y: 0,
        });
        assert!(matches!(err, Err(VirtualDisplayError::WaylandReadiness(_))));
        let st = hypr.state.lock().unwrap();
        assert!(
            !st.monitors.contains_key("PICODisplay8"),
            "Wayland readiness timeout must roll back created headless output"
        );
    }
    {
        let drop_provider = HyprlandVirtualOutputProvider::with_socket(
            hypr.socket_path.clone(),
            Arc::new(InstantWaylandWaiter {
                origin_x: 3840,
                origin_y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 60,
                fail: false,
            }),
        );
        drop_provider
            .create_output(&VirtualOutputCreateRequest {
                requested_name: "PICODisplay7".to_owned(),
                width: 2560,
                height: 1440,
                refresh_hz: 60,
                origin_x: 3840,
                origin_y: 0,
            })
            .unwrap();
        assert!(
            hypr.state
                .lock()
                .unwrap()
                .monitors
                .contains_key("PICODisplay7")
        );
        drop(drop_provider);
        assert!(
            !hypr
                .state
                .lock()
                .unwrap()
                .monitors
                .contains_key("PICODisplay7"),
            "Drop must clean up remaining Hyprland headless outputs"
        );
    }
}
