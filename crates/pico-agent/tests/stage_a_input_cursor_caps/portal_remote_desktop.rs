use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pico_agent::desktop_capture::portal_request_path_for_sender;
use pico_agent::desktop_input::{
    DesktopInputBackend, DesktopInputTier, DisplayTargetGeometry, PortalRemoteDesktopBackend,
};

use crate::common_helpers::*;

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
