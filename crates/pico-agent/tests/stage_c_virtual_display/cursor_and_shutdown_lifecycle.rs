use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use bytes::BytesMut;
use pico_agent::daemon_core::DaemonCore;
use pico_agent::desktop_capture::CapturedDesktopFrame;
use pico_agent::gui_ipc::{read_control_frame_buffered, write_control_frame};
use pico_agent::runtime::start_agent_runtime;
use pico_agent::virtual_display::{
    CreatedVirtualOutput, PortalVirtualOutputProvider, VirtualDisplayBackendKind,
    VirtualDisplayCaptureHandle, VirtualDisplayError, VirtualDisplayManager,
    VirtualOutputCreateRequest, VirtualOutputProvider, VirtualOutputResolution,
};
use pico_agent::wireless_stream::DesktopFrameProvider;
use pico_ipc::control::{
    ControlClientMessage, ControlCommand, ControlHandshake, ControlServerMessage,
    DesktopPortalCapabilities, DiagnosticLogLevel, HostCapabilities,
};
use pico_ipc::shm::TrackingShmWriter;
use pico_ipc::version::IpcVersion;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, DisplayResolution, DisplayStreamingParam,
    StartDisplayStreamingRequest,
};

use crate::harness::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cursor_observer_attached_for_virtual_first_and_physical_second_streams() {
    use pico_agent::cursor_style::{CursorBitmapSample, CursorObservation, CursorPixelFormat};
    use pico_agent::daemon_core::DaemonCore;
    use pico_agent::virtual_display::{
        CreatedVirtualOutput, VirtualDisplayBackendKind, VirtualDisplayCaptureHandle,
        VirtualDisplayError, VirtualOutputCreateRequest, VirtualOutputProvider,
    };
    use pico_agent::wireless_stream::DesktopWorkerCaptureSource;
    use pico_ipc::shm::TrackingShmWriter;

    // 1) Pure DaemonCore deterministic test (runs even without a GPU):
    //    - Virtual display starts FIRST (including PortalVirtualPipeWire!)
    //    - Physical display starts SECOND
    //    - Both receive an active cursor_observer, and observations route through cursor_style_tx!
    #[derive(Debug)]
    struct PipeWireStubProvider {
        active: Mutex<BTreeMap<String, u32>>,
    }
    impl VirtualOutputProvider for PipeWireStubProvider {
        fn backend_kind(&self) -> VirtualDisplayBackendKind {
            VirtualDisplayBackendKind::XdgPortalScreenCastVirtual
        }
        fn create_output(
            &self,
            req: &VirtualOutputCreateRequest,
        ) -> Result<CreatedVirtualOutput, VirtualDisplayError> {
            let id = format!("pw_virt_{}", self.active.lock().unwrap().len() + 1);
            self.active.lock().unwrap().insert(id.clone(), 4242);
            Ok(CreatedVirtualOutput {
                backend_handle_id: id,
                output_name: req.requested_name.clone(),
                display_name: req.requested_name.clone(),
                width: req.width,
                height: req.height,
                refresh_hz: req.refresh_hz,
                origin_x: req.origin_x,
                origin_y: req.origin_y,
                pipewire_node_id: Some(4242),
                supports_resize: false,
            })
        }
        fn resize_output(
            &self,
            _backend_handle_id: &str,
            _width: u32,
            _height: u32,
            _refresh_hz: u32,
        ) -> Result<VirtualOutputResolution, VirtualDisplayError> {
            Err(VirtualDisplayError::Unsupported)
        }
        fn capture_handle(
            &self,
            display_id: &str,
        ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError> {
            let node_id = *self
                .active
                .lock()
                .unwrap()
                .get(display_id)
                .ok_or_else(|| VirtualDisplayError::NotFound(display_id.to_owned()))?;
            let (sock, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
            Ok(VirtualDisplayCaptureHandle::PipeWireNode {
                node_id,
                pw_fd: std::os::fd::OwnedFd::from(sock),
            })
        }
        fn destroy_output(&self, display_id: &str) -> Result<(), VirtualDisplayError> {
            self.active.lock().unwrap().remove(display_id);
            Ok(())
        }
        fn destroy_all(&self) {
            self.active.lock().unwrap().clear();
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let shm_name = format!("/pico-rs-p13-cur-{}", std::process::id());
    let shm = Arc::new(TrackingShmWriter::create(&shm_name).unwrap());
    let (mut core, _rx) = DaemonCore::new(shm);
    let (cursor_tx, mut cursor_rx) = tokio::sync::mpsc::channel(16);
    core.set_cursor_style_tx(cursor_tx);
    core.set_virtual_display_provider(Some(Arc::new(PipeWireStubProvider {
        active: Mutex::new(BTreeMap::new()),
    })));
    let created = core
        .virtual_display_manager()
        .create_display(
            "virt_pw_0",
            &VirtualOutputCreateRequest {
                requested_name: "PICODisplay0".to_owned(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                origin_x: 1920,
                origin_y: 0,
            },
        )
        .expect("create PipeWire virtual display");

    // Prepare VIRTUAL stream FIRST (PortalVirtualPipeWire)
    let (virt_cfg, virt_src, _) = core
        .prepare_desktop_stream_capture_source(1, &created.desc.display_id, true)
        .expect("prepare virtual stream");
    let virt_obs = virt_cfg
        .cursor_observer
        .clone()
        .expect("virtual stream capture_config MUST carry cursor_observer");
    match virt_src {
        DesktopWorkerCaptureSource::PortalVirtualPipeWire {
            node_id,
            cursor_observer,
            ..
        } => {
            assert_eq!(node_id, 4242);
            assert!(
                cursor_observer.is_some(),
                "PortalVirtualPipeWire MUST carry cursor_observer"
            );
        }
        _ => panic!("expected PortalVirtualPipeWire capture source"),
    }

    // Prepare PHYSICAL stream SECOND
    let (phys_cfg, phys_src, _) = core
        .prepare_desktop_stream_capture_source(1, "phys_dp1", false)
        .expect("prepare physical stream");
    let phys_obs = phys_cfg
        .cursor_observer
        .clone()
        .expect("physical stream capture_config MUST ALSO carry cursor_observer");
    assert!(matches!(phys_src, DesktopWorkerCaptureSource::Auto(_)));

    // Verify both observers actually deliver cursor observations to DaemonCore!
    virt_obs.notify(CursorObservation::Hidden);
    phys_obs.notify(CursorObservation::Bitmap(CursorBitmapSample {
        width: 2,
        height: 2,
        stride: 8,
        hotspot_x: 0,
        hotspot_y: 0,
        format: CursorPixelFormat::BgraPremul,
        pixels: vec![0xff; 16],
    }));
    let first = cursor_rx
        .try_recv()
        .expect("virtual cursor observation must arrive");
    let second = cursor_rx
        .try_recv()
        .expect("physical cursor observation must arrive");
    assert_eq!(first.session_gen, 1);
    assert_eq!(second.session_gen, 1);

    // 2) Verify PortalVirtualOutputProvider requests cursor_mode = METADATA (4) when has_cursor_observer=true
    let Some(bus) = IsolatedDbusDaemon::start(tmp.path()) else {
        return;
    };
    #[derive(Default)]
    struct CursorModePortalState {
        selected_cursor_modes: Vec<u32>,
    }
    struct CursorModePortal {
        state: Arc<Mutex<CursorModePortalState>>,
    }
    #[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
    impl CursorModePortal {
        #[zbus(property)]
        async fn available_source_types(&self) -> u32 {
            7
        }
        #[zbus(property)]
        async fn available_cursor_modes(&self) -> u32 {
            5 // HIDDEN(1) | METADATA(4) -> has_cursor_observer=true selects METADATA(4) instead of HIDDEN(1)
        }
        #[zbus(property)]
        async fn version(&self) -> u32 {
            5
        }
        async fn create_session(
            &self,
            #[zbus(connection)] conn: &zbus::Connection,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
            let token = options
                .get("handle_token")
                .and_then(|v| <&str>::try_from(v).ok())
                .unwrap_or("cs")
                .to_owned();
            let req_path = zbus::zvariant::OwnedObjectPath::try_from(format!(
                "/org/freedesktop/portal/desktop/request/cur/{token}"
            ))
            .unwrap();
            let conn_c = conn.clone();
            let req_c = req_path.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let mut results: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
                results.insert(
                    "session_handle".to_owned(),
                    zbus::zvariant::Value::from("/org/freedesktop/portal/desktop/session/cur/s1")
                        .try_to_owned()
                        .unwrap(),
                );
                let _ = conn_c
                    .emit_signal(
                        Option::<zbus::names::BusName>::None,
                        &req_c,
                        "org.freedesktop.portal.Request",
                        "Response",
                        &(0u32, results),
                    )
                    .await;
            });
            Ok(req_path)
        }
        async fn select_sources(
            &self,
            #[zbus(connection)] conn: &zbus::Connection,
            _session: zbus::zvariant::ObjectPath<'_>,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
            let cm = options
                .get("cursor_mode")
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            self.state.lock().unwrap().selected_cursor_modes.push(cm);
            let token = options
                .get("handle_token")
                .and_then(|v| <&str>::try_from(v).ok())
                .unwrap_or("ss")
                .to_owned();
            let req_path = zbus::zvariant::OwnedObjectPath::try_from(format!(
                "/org/freedesktop/portal/desktop/request/cur/{token}"
            ))
            .unwrap();
            let conn_c = conn.clone();
            let req_c = req_path.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let results: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
                let _ = conn_c
                    .emit_signal(
                        Option::<zbus::names::BusName>::None,
                        &req_c,
                        "org.freedesktop.portal.Request",
                        "Response",
                        &(0u32, results),
                    )
                    .await;
            });
            Ok(req_path)
        }
        async fn start(
            &self,
            #[zbus(connection)] conn: &zbus::Connection,
            _session: zbus::zvariant::ObjectPath<'_>,
            _parent: &str,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
            let token = options
                .get("handle_token")
                .and_then(|v| <&str>::try_from(v).ok())
                .unwrap_or("st")
                .to_owned();
            let req_path = zbus::zvariant::OwnedObjectPath::try_from(format!(
                "/org/freedesktop/portal/desktop/request/cur/{token}"
            ))
            .unwrap();
            let conn_c = conn.clone();
            let req_c = req_path.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let mut props: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
                props.insert(
                    "size".to_owned(),
                    zbus::zvariant::Value::from((1920i32, 1080i32))
                        .try_to_owned()
                        .unwrap(),
                );
                let streams: Vec<(u32, HashMap<String, zbus::zvariant::OwnedValue>)> =
                    vec![(777u32, props)];
                let mut results: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
                results.insert(
                    "streams".to_owned(),
                    zbus::zvariant::Value::from(streams).try_to_owned().unwrap(),
                );
                let _ = conn_c
                    .emit_signal(
                        Option::<zbus::names::BusName>::None,
                        &req_c,
                        "org.freedesktop.portal.Request",
                        "Response",
                        &(0u32, results),
                    )
                    .await;
            });
            Ok(req_path)
        }
        async fn open_pipe_wire_remote(
            &self,
            _session: zbus::zvariant::ObjectPath<'_>,
            _options: HashMap<String, zbus::zvariant::OwnedValue>,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
            let (sock, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
            Ok(zbus::zvariant::OwnedFd::from(std::os::fd::OwnedFd::from(
                sock,
            )))
        }
    }

    let portal_state = Arc::new(Mutex::new(CursorModePortalState::default()));
    let srv_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at(
            "/org/freedesktop/portal/desktop",
            CursorModePortal {
                state: Arc::clone(&portal_state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let portal_provider =
        PortalVirtualOutputProvider::new_for_bus_address(&bus.address, true, true);
    let _ = portal_provider
        .create_output(&VirtualOutputCreateRequest {
            requested_name: "PICODisplay0".to_owned(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            origin_x: 0,
            origin_y: 0,
        })
        .expect("portal virtual output with cursor observer should succeed");
    assert_eq!(
        portal_state.lock().unwrap().selected_cursor_modes,
        vec![4],
        "Portal virtual output MUST select METADATA cursor_mode (4) when cursor observer is enabled"
    );
    drop(portal_provider);
    drop(srv_conn);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_eof_and_shutdown_stop_capture_before_destroying_virtual_outputs_and_unify_availability()
 {
    // Part A: Unified availability — DaemonStateView.virtual_display.available MUST match
    // virtual_display_manager.is_available() (false when no provider is bound, even if capability
    // override sets virtual_output_creation = true).
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = base_isolated_config(&tmp, "p14-avail");
        cfg.host_capabilities_override = Some(HostCapabilities {
            desktop_portal: DesktopPortalCapabilities {
                screencast_virtual_source: true,
                ..DesktopPortalCapabilities::default()
            },
            ..HostCapabilities::default()
        });
        // `enable_auto_virtual_display_probe = false` and `virtual_display_provider = None`
        let agent = start_agent_runtime(cfg).await.unwrap();
        assert!(
            !agent.state_rx.borrow().virtual_display.available,
            "virtual_display.available must reflect virtual_display_manager.is_available()"
        );
        let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "avail-mismatch-check".to_owned(),
                frame_rate: 60,
            }),
        ))
        .await;
        match hmd.recv_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
                assert_ne!(r.result.unwrap().result_code, 0);
            }
            other => panic!("expected rejection, got {other:?}"),
        }
        agent.shutdown().await;
    }

    // Part B: Direct cleanup_for_shutdown() calls virtual_display_manager.close_all() even for
    // orphaned outputs not referenced by an AuthorizedSession.
    {
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let provider = Arc::new(OrderedTeardownProvider {
            events: Arc::clone(&events),
            next_seq: AtomicU32::new(0),
            active: Mutex::new(BTreeMap::new()),
        });
        let manager = Arc::new(VirtualDisplayManager::with_provider(
            Arc::clone(&provider) as Arc<dyn VirtualOutputProvider>
        ));
        let _ = manager
            .create_display(
                "orphan_vd_0",
                &VirtualOutputCreateRequest {
                    requested_name: "PICODisplay0".to_owned(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    origin_x: 1920,
                    origin_y: 0,
                },
            )
            .unwrap();
        assert_eq!(manager.active_count(), 1);

        let shm = Arc::new(
            TrackingShmWriter::create(&format!("pico-stage-c-p14-{}", std::process::id())).unwrap(),
        );
        let (mut core, _rx) = DaemonCore::new(shm);
        core.set_virtual_display_manager(Arc::clone(&manager));
        core.cleanup_for_shutdown();
        assert_eq!(
            manager.active_count(),
            0,
            "cleanup_for_shutdown() MUST invoke virtual_display_manager.close_all()"
        );
        assert!(events.lock().unwrap().contains(&"vdisp_destroyed"));
    }

    // Part C: Active virtual display stream on (1) GUI DisconnectActiveSession and (2) TCP EOF
    // MUST stop capture worker BEFORE destroying virtual output!
    #[derive(Debug)]
    struct OrderedTeardownProvider {
        events: Arc<Mutex<Vec<&'static str>>>,
        next_seq: AtomicU32,
        active: Mutex<BTreeMap<String, ()>>,
    }
    impl VirtualOutputProvider for OrderedTeardownProvider {
        fn backend_kind(&self) -> VirtualDisplayBackendKind {
            VirtualDisplayBackendKind::XdgPortalScreenCastVirtual
        }
        fn backend_name(&self) -> &'static str {
            "Ordered Teardown Test Provider"
        }
        fn create_output(
            &self,
            req: &VirtualOutputCreateRequest,
        ) -> Result<CreatedVirtualOutput, VirtualDisplayError> {
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            let id = format!("ord_vd_{seq}");
            self.active.lock().unwrap().insert(id.clone(), ());
            Ok(CreatedVirtualOutput {
                backend_handle_id: id.clone(),
                output_name: id,
                display_name: req.requested_name.clone(),
                width: req.width,
                height: req.height,
                refresh_hz: req.refresh_hz,
                origin_x: req.origin_x,
                origin_y: req.origin_y,
                pipewire_node_id: None,
                supports_resize: true,
            })
        }
        fn resize_output(
            &self,
            _: &str,
            width: u32,
            height: u32,
            refresh_hz: u32,
        ) -> Result<VirtualOutputResolution, VirtualDisplayError> {
            Ok(VirtualOutputResolution {
                width,
                height,
                refresh_hz,
                origin_x: 0,
                origin_y: 0,
            })
        }
        fn capture_handle(
            &self,
            id: &str,
        ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError> {
            if self.active.lock().unwrap().contains_key(id) {
                Err(VirtualDisplayError::Unsupported)
            } else {
                Err(VirtualDisplayError::NotFound(id.to_owned()))
            }
        }
        fn destroy_output(&self, id: &str) -> Result<(), VirtualDisplayError> {
            if self.active.lock().unwrap().remove(id).is_some() {
                self.events.lock().unwrap().push("vdisp_destroyed");
            }
            Ok(())
        }
        fn destroy_all(&self) {
            let n = self.active.lock().unwrap().len();
            self.active.lock().unwrap().clear();
            for _ in 0..n {
                self.events.lock().unwrap().push("vdisp_destroyed");
            }
        }
    }

    struct DropRecordingProvider {
        events: Arc<Mutex<Vec<&'static str>>>,
    }
    impl DesktopFrameProvider for DropRecordingProvider {
        fn next_frame(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<CapturedDesktopFrame>, String> {
            thread::sleep(timeout.min(Duration::from_millis(15)));
            Ok(None)
        }
    }
    impl Drop for DropRecordingProvider {
        fn drop(&mut self) {
            self.events.lock().unwrap().push("capture_stopped");
        }
    }

    for disconnect_via_gui in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let provider = Arc::new(OrderedTeardownProvider {
            events: Arc::clone(&events),
            next_seq: AtomicU32::new(0),
            active: Mutex::new(BTreeMap::new()),
        });
        let events_for_cap = Arc::clone(&events);
        let mut cfg = base_isolated_config(
            &tmp,
            if disconnect_via_gui {
                "p14-gui"
            } else {
                "p14-eof"
            },
        );
        let gui_sock = cfg.runtime_paths.gui_socket();
        cfg.virtual_display_provider =
            Some(Arc::clone(&provider) as Arc<dyn VirtualOutputProvider>);
        cfg.desktop_frame_provider_factory = Some(Arc::new(move |_, _, _| {
            Ok(Box::new(DropRecordingProvider {
                events: Arc::clone(&events_for_cap),
            }) as Box<dyn DesktopFrameProvider>)
        }));

        let agent = start_agent_runtime(cfg).await.unwrap();
        let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "ord-add".to_owned(),
                frame_rate: 60,
            }),
        ))
        .await;
        let vdisp_id = match hmd.recv_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
                r.display_info.unwrap().display_id
            }
            other => panic!("expected AddVirtualDisplayResponse, got {other:?}"),
        };
        let _ = hmd.recv_ch1().await; // UpdateDisplay

        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
                request_id: "ord-start".to_owned(),
                streaming_params: vec![DisplayStreamingParam {
                    display_id: vdisp_id.clone(),
                    resolution: Some(DisplayResolution {
                        width: 1280.0,
                        height: 720.0,
                        scale: 1.0,
                    }),
                    frame_rate: 60,
                    bitrate_kbps: 15_000,
                    reason: None,
                    capture_resolution: None,
                }],
            }),
        ))
        .await;
        // Wait for StartDisplayStreamingResponse
        loop {
            if matches!(
                hmd.recv_ch1().await,
                Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(_))
            ) {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        if disconnect_via_gui {
            let mut gui = tokio::net::UnixStream::connect(&gui_sock).await.unwrap();
            write_control_frame(
                &mut gui,
                &ControlClientMessage::Handshake(ControlHandshake {
                    client_version: IpcVersion::CURRENT,
                    initial_log_level: DiagnosticLogLevel::Warn,
                }),
            )
            .await
            .unwrap();
            let mut buf = BytesMut::new();
            let _: ControlServerMessage = read_control_frame_buffered(&mut gui, &mut buf)
                .await
                .unwrap();
            write_control_frame(
                &mut gui,
                &ControlClientMessage::Request {
                    request_id: 55,
                    command: ControlCommand::DisconnectActiveSession,
                },
            )
            .await
            .unwrap();
            loop {
                let msg: ControlServerMessage = read_control_frame_buffered(&mut gui, &mut buf)
                    .await
                    .unwrap();
                if matches!(msg, ControlServerMessage::Response { request_id: 55, .. }) {
                    break;
                }
            }
        } else {
            drop(hmd);
        }

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if events.lock().unwrap().contains(&"vdisp_destroyed") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("virtual display must be destroyed on disconnect/EOF");

        // Give worker thread a moment to settle if GPU spawned a worker.
        tokio::time::sleep(Duration::from_millis(60)).await;
        let log = events.lock().unwrap().clone();
        if let Some(cap_idx) = log.iter().position(|&e| e == "capture_stopped") {
            let vdisp_idx = log
                .iter()
                .position(|&e| e == "vdisp_destroyed")
                .expect("vdisp_destroyed recorded");
            assert!(
                cap_idx < vdisp_idx,
                "capture_stopped MUST precede vdisp_destroyed (disconnect_via_gui={disconnect_via_gui}): {log:?}"
            );
        }

        agent.shutdown().await;
    }
}
