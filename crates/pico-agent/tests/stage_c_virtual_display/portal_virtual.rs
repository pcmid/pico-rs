use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pico_agent::desktop_capture::portal_request_path_for_sender;
use pico_agent::runtime::start_agent_runtime;
use pico_agent::virtual_display::{
    PORTAL_SOURCE_TYPE_VIRTUAL, PortalVirtualOutputProvider, VirtualDisplayBackendKind,
    VirtualDisplayCaptureHandle, VirtualDisplayError, VirtualDisplayManager,
    VirtualOutputCreateRequest, VirtualOutputProvider,
};
use pico_ipc::control::{DesktopPortalCapabilities, HostCapabilities};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, CloseDisplayRequest, DisplayResolution, SetDisplayResolutionRequest,
};

use crate::harness::*;

// =============================================================================
// 3. XDG Desktop Portal ScreenCast `VIRTUAL (types = 4)` isolated D-Bus test
// =============================================================================

#[derive(Default)]
struct MockPortalState {
    available_source_types: u32,
    selected_types: Vec<u32>,
    selected_multiple: Vec<bool>,
    opened_sessions: Vec<String>,
    closed_sessions: Vec<String>,
    next_session_seq: AtomicU32,
}

struct MockPortalSession {
    path: String,
    state: Arc<Mutex<MockPortalState>>,
}

#[zbus::interface(name = "org.freedesktop.portal.Session")]
impl MockPortalSession {
    async fn close(&self) -> zbus::fdo::Result<()> {
        self.state
            .lock()
            .unwrap()
            .closed_sessions
            .push(self.path.clone());
        Ok(())
    }
}

struct MockPortalScreenCastVirtual {
    state: Arc<Mutex<MockPortalState>>,
}

#[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
impl MockPortalScreenCastVirtual {
    #[zbus(property)]
    async fn available_source_types(&self) -> u32 {
        self.state.lock().unwrap().available_source_types
    }

    #[zbus(property)]
    async fn available_cursor_modes(&self) -> u32 {
        7
    }

    async fn create_session(
        &self,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().unwrap().as_str();
        let tok = options
            .get("handle_token")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .unwrap_or_else(|| "create".to_owned());
        let req_path = portal_request_path_for_sender(sender, &tok);
        let seq = self
            .state
            .lock()
            .unwrap()
            .next_session_seq
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        let sess_path = format!("/org/freedesktop/portal/desktop/session/mock/vdisp_{seq}");
        self.state
            .lock()
            .unwrap()
            .opened_sessions
            .push(sess_path.clone());

        let mut results: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
        results.insert(
            "session_handle".to_owned(),
            zbus::zvariant::Value::from(sess_path),
        );
        conn.emit_signal(
            Some(sender),
            req_path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(0u32, results),
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        zbus::zvariant::OwnedObjectPath::try_from(req_path)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    async fn select_sources(
        &self,
        _session_handle: zbus::zvariant::ObjectPath<'_>,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().unwrap().as_str();
        let tok = options
            .get("handle_token")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .unwrap_or_else(|| "sel".to_owned());
        let types = options
            .get("types")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let multiple = options
            .get("multiple")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(true);
        {
            let mut st = self.state.lock().unwrap();
            st.selected_types.push(types);
            st.selected_multiple.push(multiple);
        }

        let req_path = portal_request_path_for_sender(sender, &tok);
        let results: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
        conn.emit_signal(
            Some(sender),
            req_path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(0u32, results),
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        zbus::zvariant::OwnedObjectPath::try_from(req_path)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    async fn start(
        &self,
        _session_handle: zbus::zvariant::ObjectPath<'_>,
        _parent_window: &str,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().unwrap().as_str();
        let tok = options
            .get("handle_token")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .unwrap_or_else(|| "start".to_owned());
        let req_path = portal_request_path_for_sender(sender, &tok);

        let mut props: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
        props.insert(
            "size".to_owned(),
            zbus::zvariant::OwnedValue::try_from(zbus::zvariant::Value::from((1920i32, 1080i32)))
                .unwrap(),
        );
        props.insert(
            "position".to_owned(),
            zbus::zvariant::OwnedValue::try_from(zbus::zvariant::Value::from((3840i32, 0i32)))
                .unwrap(),
        );
        props.insert(
            "source_type".to_owned(),
            zbus::zvariant::OwnedValue::from(PORTAL_SOURCE_TYPE_VIRTUAL),
        );
        let streams: Vec<(u32, HashMap<String, zbus::zvariant::OwnedValue>)> =
            vec![(7742u32, props)];

        let mut results: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
        results.insert("streams".to_owned(), zbus::zvariant::Value::from(streams));

        conn.emit_signal(
            Some(sender),
            req_path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(0u32, results),
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        zbus::zvariant::OwnedObjectPath::try_from(req_path)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    async fn open_pipe_wire_remote(
        &self,
        _session_handle: zbus::zvariant::ObjectPath<'_>,
        _options: HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
        // Create an isolated pipe FD simulating a PipeWire remote socket FD.
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(zbus::fdo::Error::Failed("pipe2 failed".to_owned()));
        }
        unsafe {
            libc::close(fds[1]);
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        Ok(zbus::zvariant::OwnedFd::from(owned))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn portal_screencast_virtual_source_4_session_bind_fixed_resize_and_close_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let Some(dbus) = IsolatedDbusDaemon::start(tmp.path()) else {
        panic!("dbus-daemon is required for isolated Portal VIRTUAL test");
    };

    let portal_state = Arc::new(Mutex::new(MockPortalState {
        available_source_types: 1 | PORTAL_SOURCE_TYPE_VIRTUAL,
        ..MockPortalState::default()
    }));

    let mut server_builder = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at(
            "/org/freedesktop/portal/desktop",
            MockPortalScreenCastVirtual {
                state: Arc::clone(&portal_state),
            },
        )
        .unwrap();
    for seq in 1..=4u32 {
        let sess_path = format!("/org/freedesktop/portal/desktop/session/mock/vdisp_{seq}");
        server_builder = server_builder
            .serve_at(
                sess_path.clone(),
                MockPortalSession {
                    path: sess_path,
                    state: Arc::clone(&portal_state),
                },
            )
            .unwrap();
    }
    let _server_conn = server_builder
        .build()
        .await
        .expect("failed to mount mock Portal ScreenCast service");

    let provider = Arc::new(PortalVirtualOutputProvider::new_for_bus_address(
        dbus.address.clone(),
        true,
        false,
    ));

    // 1) Direct manager check: capture_handle returns PipeWireNode(7742) with valid CLOEXEC FD
    let mgr = VirtualDisplayManager::with_provider(
        Arc::clone(&provider) as Arc<dyn VirtualOutputProvider>
    );
    let created = mgr
        .create_display(
            "portal_vd_direct",
            &VirtualOutputCreateRequest {
                requested_name: "PICODisplay0".to_owned(),
                width: 2560,
                height: 1440,
                refresh_hz: 90,
                origin_x: 3840,
                origin_y: 0,
            },
        )
        .expect("Portal VIRTUAL create_display should succeed");
    assert_eq!(created.pipewire_node_id, Some(7742));
    assert_eq!((created.desc.width, created.desc.height), (1920, 1080));
    assert_eq!(
        (created.desc.position_x, created.desc.position_y),
        (3840, 0)
    );
    assert!(!created.supports_resize);

    match mgr.capture_handle("portal_vd_direct").unwrap() {
        VirtualDisplayCaptureHandle::PipeWireNode { node_id, pw_fd } => {
            assert_eq!(node_id, 7742);
            assert!(pw_fd.as_raw_fd() >= 0);
            let flags = unsafe { libc::fcntl(pw_fd.as_raw_fd(), libc::F_GETFD) };
            assert_ne!(
                flags & libc::FD_CLOEXEC,
                0,
                "PipeWire FD must be FD_CLOEXEC"
            );
        }
        other => panic!("expected PipeWireNode capture handle, got {other:?}"),
    }

    {
        let st = portal_state.lock().unwrap();
        assert_eq!(st.selected_types, vec![PORTAL_SOURCE_TYPE_VIRTUAL]);
        assert_eq!(st.selected_multiple, vec![false]);
        assert_eq!(st.opened_sessions.len(), 1);
    }

    // Drop manager -> automatically invokes org.freedesktop.portal.Session.Close()!
    drop(mgr);
    assert_eq!(
        portal_state.lock().unwrap().closed_sessions.len(),
        1,
        "dropping VirtualDisplayManager must close Portal ScreenCast VIRTUAL session"
    );

    // 2) Full DaemonCore / runtime Ch1 roundtrip: Add -> fixed-size SetDisplayResolution -> Close
    let mut cfg = base_isolated_config(&tmp, "portal");
    cfg.host_capabilities_override = Some(HostCapabilities {
        desktop_portal: DesktopPortalCapabilities {
            screencast_virtual_source: true,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    });
    cfg.virtual_display_provider = Some(Arc::clone(&provider) as Arc<dyn VirtualOutputProvider>);
    let agent = start_agent_runtime(cfg).await.unwrap();
    assert_eq!(
        agent
            .state_rx
            .borrow()
            .virtual_display
            .backend_name
            .as_deref(),
        Some(VirtualDisplayBackendKind::XdgPortalScreenCastVirtual.label())
    );

    let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "portal-add-1".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    let vdisp_id = match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
            let info = r.display_info.unwrap();
            let cur = info.current_resolution.unwrap();
            assert_eq!((cur.width as u32, cur.height as u32), (1920, 1080));
            info.display_id
        }
        other => panic!("expected AddVirtualDisplayResponse, got {other:?}"),
    };
    let _ = hmd.recv_ch1().await; // UpdateDisplay(add=true)

    // Fixed-size Portal session honestly returns & syncs actual 1920x1080 resolution
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "portal-res-1".to_owned(),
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
            let applied = r.resolution.unwrap();
            assert_eq!(
                (applied.width as u32, applied.height as u32),
                (1920, 1080),
                "fixed-size Portal session must truthfully report its actual stream resolution"
            );
        }
        other => panic!("expected SetDisplayResolutionResponse, got {other:?}"),
    }
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(ev)) => {
            let cur = ev.display_info[0].current_resolution.as_ref().unwrap();
            assert_eq!((cur.width as u32, cur.height as u32), (1920, 1080));
        }
        other => panic!("expected UpdateDisplayLayoutEvent, got {other:?}"),
    }

    // CloseDisplayRequest closes Portal session immediately
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(
        CloseDisplayRequest {
            request_id: "portal-close-1".to_owned(),
            display_id: vec![vdisp_id.clone()],
        },
    )))
    .await;
    let _ = hmd.recv_ch1().await;
    let _ = hmd.recv_ch1().await;
    assert_eq!(portal_state.lock().unwrap().closed_sessions.len(), 2);

    // 3) When AvailableSourceTypes lacks bit 4 (VIRTUAL), Portal provider rejects with Unsupported
    portal_state.lock().unwrap().available_source_types = 1; // MONITOR only
    let err = provider.create_output(&VirtualOutputCreateRequest {
        requested_name: "PICODisplay1".to_owned(),
        width: 2560,
        height: 1440,
        refresh_hz: 60,
        origin_x: 3840,
        origin_y: 0,
    });
    assert!(matches!(err, Err(VirtualDisplayError::Unsupported)));

    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portal_virtual_output_caller_timeout_auto_closes_orphaned_session() {
    let tmp = tempfile::tempdir().unwrap();
    let Some(bus) = IsolatedDbusDaemon::start(tmp.path()) else {
        eprintln!("dbus-daemon not found; skipping Portal caller timeout rollback test");
        return;
    };

    #[derive(Default)]
    struct SlowPortalState {
        closed_sessions: Vec<String>,
        next_seq: AtomicU32,
    }
    struct SlowSession {
        path: String,
        state: Arc<Mutex<SlowPortalState>>,
    }
    #[zbus::interface(name = "org.freedesktop.portal.Session")]
    impl SlowSession {
        async fn close(&self) -> zbus::fdo::Result<()> {
            self.state
                .lock()
                .unwrap()
                .closed_sessions
                .push(self.path.clone());
            Ok(())
        }
    }
    struct SlowStartScreenCast {
        state: Arc<Mutex<SlowPortalState>>,
    }
    #[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
    impl SlowStartScreenCast {
        #[zbus(property)]
        async fn available_source_types(&self) -> u32 {
            PORTAL_SOURCE_TYPE_VIRTUAL
        }
        #[zbus(property)]
        async fn available_cursor_modes(&self) -> u32 {
            7
        }
        async fn create_session(
            &self,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
            #[zbus(header)] hdr: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
            let sender = hdr.sender().unwrap().as_str();
            let tok = options
                .get("handle_token")
                .and_then(|v| v.downcast_ref::<String>().ok())
                .unwrap_or_else(|| "c".to_owned());
            let req_path = portal_request_path_for_sender(sender, &tok);
            let seq = self
                .state
                .lock()
                .unwrap()
                .next_seq
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            let sess_path = format!("/org/freedesktop/portal/desktop/session/mock/slow_{seq}");
            let _ = conn
                .object_server()
                .at(
                    sess_path.as_str(),
                    SlowSession {
                        path: sess_path.clone(),
                        state: Arc::clone(&self.state),
                    },
                )
                .await;
            let mut res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            res.insert(
                "session_handle".to_owned(),
                zbus::zvariant::Value::from(sess_path),
            );
            let _ = conn
                .emit_signal(
                    Some(sender),
                    req_path.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, res),
                )
                .await;
            Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
        }
        async fn select_sources(
            &self,
            _session: zbus::zvariant::ObjectPath<'_>,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
            #[zbus(header)] hdr: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
            let sender = hdr.sender().unwrap().as_str();
            let tok = options
                .get("handle_token")
                .and_then(|v| v.downcast_ref::<String>().ok())
                .unwrap_or_else(|| "s".to_owned());
            let req_path = portal_request_path_for_sender(sender, &tok);
            let res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            let _ = conn
                .emit_signal(
                    Some(sender),
                    req_path.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, res),
                )
                .await;
            Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
        }
        async fn start(
            &self,
            _session: zbus::zvariant::ObjectPath<'_>,
            _parent: &str,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
            #[zbus(header)] hdr: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
            let sender = hdr.sender().unwrap().as_str().to_owned();
            let tok = options
                .get("handle_token")
                .and_then(|v| v.downcast_ref::<String>().ok())
                .unwrap_or_else(|| "st".to_owned());
            let req_path = portal_request_path_for_sender(&sender, &tok);
            let conn_bg = conn.clone();
            let req_bg = req_path.clone();
            // Deliberately complete Start AFTER caller_wait_timeout (80ms) expires!
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(240)).await;
                let mut props: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
                props.insert(
                    "size".to_owned(),
                    zbus::zvariant::OwnedValue::try_from(zbus::zvariant::Value::from((
                        2560i32, 1440i32,
                    )))
                    .unwrap(),
                );
                let streams: Vec<(u32, HashMap<String, zbus::zvariant::OwnedValue>)> =
                    vec![(501u32, props)];
                let mut res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
                res.insert("streams".to_owned(), zbus::zvariant::Value::from(streams));
                let _ = conn_bg
                    .emit_signal(
                        Some(sender.as_str()),
                        req_bg.as_str(),
                        "org.freedesktop.portal.Request",
                        "Response",
                        &(0u32, res),
                    )
                    .await;
            });
            Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
        }
        async fn open_pipe_wire_remote(
            &self,
            _session: zbus::zvariant::ObjectPath<'_>,
            _options: HashMap<String, zbus::zvariant::OwnedValue>,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
            let (a, _b) = UnixStream::pair().unwrap();
            let owned: OwnedFd = a.into();
            Ok(owned.into())
        }
    }

    let state = Arc::new(Mutex::new(SlowPortalState::default()));
    let srv_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at(
            "/org/freedesktop/portal/desktop",
            SlowStartScreenCast {
                state: Arc::clone(&state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let provider = PortalVirtualOutputProvider::new_for_bus_address(&bus.address, true, true)
        .with_timeouts(Duration::from_secs(2), Duration::from_secs(2))
        .with_caller_wait_timeout(Duration::from_millis(80));
    let req = VirtualOutputCreateRequest {
        requested_name: "PICODisplay0".to_owned(),
        width: 2560,
        height: 1440,
        refresh_hz: 90,
        origin_x: 1920,
        origin_y: 0,
    };
    let err = provider
        .create_output(&req)
        .expect_err("caller_wait_timeout must expire before delayed Start finishes");
    assert!(matches!(err, VirtualDisplayError::Portal(_)));

    // Wait for worker to finish delayed Start, detect dropped reply_rx, and auto-close session!
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !state.lock().unwrap().closed_sessions.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("Portal worker MUST close orphaned session when caller timed out");

    drop(provider);
    drop(srv_conn);
}
