use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use pico_agent::desktop_capture::portal_request_path_for_sender;
use pico_agent::desktop_input::{
    DesktopInputBackend, DesktopInputTier, PortalRemoteDesktopBackend,
};
use reis::{PendingRequestResult, eis, handshake::EisHandshaker};

use crate::common_helpers::*;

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
