use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use zbus::zvariant::{ObjectPath, OwnedFd as ZbusOwnedFd, OwnedObjectPath, Value};

use super::eis::EiInputClient;
use super::portal_dbus::{
    PORTAL_AXIS_HORIZONTAL, PORTAL_AXIS_VERTICAL, PORTAL_RD_NON_INTERACTIVE_TIMEOUT,
    PORTAL_RD_START_TIMEOUT, PORTAL_SCREENCAST_SOURCE_MONITOR, PortalRemoteStreamTarget,
    build_rd_proxy_async, build_sc_proxy_async, call_portal_request_cancellable,
    close_portal_session_async, connect_portal_bus_async, create_rd_session_async,
    next_portal_rd_token_id, parse_portal_remote_streams, select_portal_remote_stream,
    select_rd_devices_async, start_rd_session_async, wait_cancelled,
};
use super::types::{
    DesktopInputBackend, DesktopInputTier, DisplayTargetGeometry, PressedInputState,
    ScrollDetentAccumulator, clamp_norm_coord,
};
use crate::desktop_capture::portal_request_path_for_sender;

// =============================================================================
// Tier 2B: XDG RemoteDesktop Portal (ConnectToEIS -> DBus Notify* fallback)
// =============================================================================

enum PortalTransport {
    Eis(Box<EiInputClient>),
    DbusNotify {
        streams: Vec<PortalRemoteStreamTarget>,
        displays: Vec<DisplayTargetGeometry>,
        pressed: PressedInputState,
        scroll_acc: ScrollDetentAccumulator,
    },
}

/// Tier 2 backend backed by `org.freedesktop.portal.RemoteDesktop`.
pub struct PortalRemoteDesktopBackend {
    rt: tokio::runtime::Runtime,
    conn: zbus::Connection,
    session_handle: OwnedObjectPath,
    restore_token: Option<String>,
    transport: PortalTransport,
}

impl PortalRemoteDesktopBackend {
    /// Open an XDG RemoteDesktop Portal session (keyboard + pointer, `persist_mode = 2`),
    /// preferring `ConnectToEIS` (`reis`) and falling back to DBus `Notify*` calls when valid
    /// non-zero ScreenCast streams are negotiated on the same Portal session.
    pub fn connect(restore_token: Option<&str>) -> Result<Self, String> {
        Self::connect_internal(
            None,
            restore_token,
            PORTAL_RD_NON_INTERACTIVE_TIMEOUT,
            PORTAL_RD_START_TIMEOUT,
            None,
        )
    }

    /// Open a RemoteDesktop Portal session with an optional cancellation channel so daemon
    /// shutdown immediately aborts in-flight Portal prompts and closes any open session.
    pub fn connect_with_cancel(
        restore_token: Option<&str>,
        cancel_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<Self, String> {
        Self::connect_internal(
            None,
            restore_token,
            PORTAL_RD_NON_INTERACTIVE_TIMEOUT,
            PORTAL_RD_START_TIMEOUT,
            cancel_rx,
        )
    }

    /// Connect to an explicit D-Bus address with custom timeouts and cancellation (used by
    /// isolated private `dbus-daemon` regression tests).
    pub fn connect_with_bus_address_and_timeouts(
        bus_address: &str,
        restore_token: Option<&str>,
        non_interactive_timeout: Duration,
        start_timeout: Duration,
        cancel_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<Self, String> {
        Self::connect_internal(
            Some(bus_address),
            restore_token,
            non_interactive_timeout,
            start_timeout,
            cancel_rx,
        )
    }

    fn connect_internal(
        bus_address: Option<&str>,
        restore_token: Option<&str>,
        non_interactive_timeout: Duration,
        start_timeout: Duration,
        mut cancel_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<Self, String> {
        if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            return Err("RemoteDesktop Portal connect cancelled before start".to_owned());
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("failed to build Portal RemoteDesktop tokio runtime: {e}"))?;

        let (conn, session_handle, new_restore_token, transport) = rt.block_on(async {
            let conn = connect_portal_bus_async(bus_address, non_interactive_timeout).await?;

            let unique_name = conn
                .unique_name()
                .ok_or_else(|| "DBus connection has no unique name".to_owned())?
                .as_str()
                .to_owned();
            let pid = std::process::id();
            let rd_proxy = build_rd_proxy_async(&conn).await?;

            // =========================================================================
            // Phase 1 (standard EIS primary path): CreateSession -> SelectDevices ->
            // Start -> ConnectToEIS with ZERO ScreenCast calls.
            // =========================================================================
            let phase1_seq = next_portal_rd_token_id();
            let phase1_session = create_rd_session_async(
                &conn,
                &rd_proxy,
                &unique_name,
                pid,
                phase1_seq,
                non_interactive_timeout,
                cancel_rx.as_mut(),
            )
            .await?;

            enum Phase1Outcome {
                EisReady {
                    session_handle: OwnedObjectPath,
                    restore_token: Option<String>,
                    client: Box<EiInputClient>,
                },
                FallbackToDbus {
                    phase1_restore_token: Option<String>,
                    eis_reason: String,
                },
            }

            let phase1_res: Result<Phase1Outcome, String> = async {
                let session_path_ref: ObjectPath<'_> = phase1_session.as_ref();

                // 1.2 RemoteDesktop.SelectDevices (KEYBOARD=1 | POINTER=2 = 3, persist_mode = 2)
                select_rd_devices_async(
                    &conn,
                    &rd_proxy,
                    &session_path_ref,
                    &unique_name,
                    pid,
                    phase1_seq,
                    restore_token,
                    non_interactive_timeout,
                    cancel_rx.as_mut(),
                )
                .await?;

                // 1.3 RemoteDesktop.Start (NO ScreenCast.SelectSources called in Phase 1).
                //     If the user cancels/rejects (code != 0) or Start times out / fails, return
                //     immediately without opening a second authorization prompt.
                let start_results = start_rd_session_async(
                    &conn,
                    &rd_proxy,
                    &session_path_ref,
                    &unique_name,
                    pid,
                    phase1_seq,
                    start_timeout,
                    cancel_rx.as_mut(),
                )
                .await?;

                let phase1_restore_token = start_results
                    .get("restore_token")
                    .and_then(|v| <&str>::try_from(v).ok())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);

                // 1.4 RemoteDesktop.ConnectToEIS
                let eis_opts: HashMap<&str, Value<'_>> = HashMap::new();
                let eis_body = (session_path_ref.clone(), eis_opts);
                let mut cancel_ref = cancel_rx.as_mut();
                let eis_call = tokio::select! {
                    res = rd_proxy.call::<_, _, ZbusOwnedFd>("ConnectToEIS", &eis_body) => Some(res),
                    () = wait_cancelled(&mut cancel_ref) => {
                        return Err("RemoteDesktop.ConnectToEIS cancelled".to_owned());
                    }
                    () = tokio::time::sleep(non_interactive_timeout) => None,
                };

                match eis_call {
                    Some(Ok(zbus_fd)) => {
                        let owned_fd: OwnedFd = zbus_fd.into();
                        let stream = UnixStream::from(owned_fd);
                        match EiInputClient::from_stream(stream, "pico-rs-desktop-input") {
                            Ok(client) => {
                                tracing::info!(
                                    target: super::LOG_TARGET,
                                    "initialized Tier 2 RemoteDesktop Portal + EIS backend"
                                );
                                Ok(Phase1Outcome::EisReady {
                                    session_handle: phase1_session.clone(),
                                    restore_token: phase1_restore_token,
                                    client: Box::new(client),
                                })
                            }
                            Err(err) => {
                                tracing::warn!(
                                    target: super::LOG_TARGET,
                                    ?err,
                                    "RemoteDesktop ConnectToEIS handshake failed; closing Portal session"
                                );
                                Err(format!("RemoteDesktop EIS handshake failed: {err}"))
                            }
                        }
                    }
                    Some(Err(err)) => Ok(Phase1Outcome::FallbackToDbus {
                        phase1_restore_token,
                        eis_reason: err.to_string(),
                    }),
                    None => Ok(Phase1Outcome::FallbackToDbus {
                        phase1_restore_token,
                        eis_reason: format!(
                            "timed out calling RemoteDesktop.ConnectToEIS ({non_interactive_timeout:?})"
                        ),
                    }),
                }
            }
            .await;

            let (phase1_restore_token, eis_reason) = match phase1_res {
                Ok(Phase1Outcome::EisReady {
                    session_handle,
                    restore_token,
                    client,
                }) => {
                    return Ok((
                        conn,
                        session_handle,
                        restore_token,
                        PortalTransport::Eis(client),
                    ));
                }
                Ok(Phase1Outcome::FallbackToDbus {
                    phase1_restore_token,
                    eis_reason,
                }) => {
                    // Cleanly close the Phase 1 session before opening the Phase 2 DBus fallback session.
                    close_portal_session_async(&conn, &phase1_session).await;
                    (phase1_restore_token, eis_reason)
                }
                Err(err) => {
                    close_portal_session_async(&conn, &phase1_session).await;
                    return Err(err);
                }
            };

            if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                return Err(
                    "RemoteDesktop Portal DBus fallback cancelled before Phase 2 session"
                        .to_owned(),
                );
            }

            tracing::info!(
                target: super::LOG_TARGET,
                reason = %eis_reason,
                "RemoteDesktop ConnectToEIS unavailable after Phase 1 Start; opening Phase 2 session with ScreenCast.SelectSources for DBus Notify* fallback"
            );

            // =========================================================================
            // Phase 2 (on-demand DBus Notify* fallback): CreateSession ->
            // RemoteDesktop.SelectDevices (reusing restore_token) ->
            // ScreenCast.SelectSources -> RemoteDesktop.Start -> strict stream validation.
            // =========================================================================
            let phase2_seq = next_portal_rd_token_id();
            let phase2_session = create_rd_session_async(
                &conn,
                &rd_proxy,
                &unique_name,
                pid,
                phase2_seq,
                non_interactive_timeout,
                cancel_rx.as_mut(),
            )
            .await?;

            let phase2_res: Result<(Option<String>, PortalTransport), String> = async {
                let session_path_ref: ObjectPath<'_> = phase2_session.as_ref();
                let effective_input_token = phase1_restore_token.as_deref().or(restore_token);

                select_rd_devices_async(
                    &conn,
                    &rd_proxy,
                    &session_path_ref,
                    &unique_name,
                    pid,
                    phase2_seq,
                    effective_input_token,
                    non_interactive_timeout,
                    cancel_rx.as_mut(),
                )
                .await?;

                let sc_proxy = build_sc_proxy_async(&conn).await?;
                let sc_token = format!("pico_rd_scsel_{pid}_{phase2_seq}");
                let sc_req_path = portal_request_path_for_sender(&unique_name, &sc_token);
                let _ = call_portal_request_cancellable(
                    &conn,
                    &sc_req_path,
                    non_interactive_timeout,
                    cancel_rx.as_mut(),
                    || async {
                        let mut sc_opts: HashMap<&str, Value<'_>> = HashMap::new();
                        sc_opts.insert("handle_token", Value::from(sc_token.as_str()));
                        sc_opts.insert("types", Value::from(PORTAL_SCREENCAST_SOURCE_MONITOR));
                        sc_opts.insert("multiple", Value::from(true));
                        sc_proxy
                            .call::<_, _, OwnedObjectPath>(
                                "SelectSources",
                                &(session_path_ref.clone(), sc_opts),
                            )
                            .await
                            .map_err(|e| format!("ScreenCast.SelectSources failed: {e}"))
                    },
                )
                .await?;

                let start_results = start_rd_session_async(
                    &conn,
                    &rd_proxy,
                    &session_path_ref,
                    &unique_name,
                    pid,
                    phase2_seq,
                    start_timeout,
                    cancel_rx.as_mut(),
                )
                .await?;

                let phase2_restore_token = start_results
                    .get("restore_token")
                    .and_then(|v| <&str>::try_from(v).ok())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or(phase1_restore_token);

                let streams = parse_portal_remote_streams(&start_results);
                if streams.is_empty() {
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        "RemoteDesktop Phase 2 Start returned no valid non-zero ScreenCast stream with positive size; closing session and falling back"
                    );
                    return Err(
                        "RemoteDesktop DBus fallback lacks a valid non-zero ScreenCast stream with positive size"
                            .to_owned(),
                    );
                }

                tracing::info!(
                    target: super::LOG_TARGET,
                    stream_count = streams.len(),
                    "initialized Tier 2 RemoteDesktop Portal DBus Notify* fallback backend"
                );
                Ok((
                    phase2_restore_token,
                    PortalTransport::DbusNotify {
                        streams,
                        displays: Vec::new(),
                        pressed: PressedInputState::default(),
                        scroll_acc: ScrollDetentAccumulator::default(),
                    },
                ))
            }
            .await;

            match phase2_res {
                Ok((new_restore_token, transport)) => {
                    Ok((conn, phase2_session, new_restore_token, transport))
                }
                Err(err) => {
                    close_portal_session_async(&conn, &phase2_session).await;
                    Err(err)
                }
            }
        })?;

        Ok(Self {
            rt,
            conn,
            session_handle,
            restore_token: new_restore_token,
            transport,
        })
    }

    pub fn restore_token(&self) -> Option<&str> {
        self.restore_token.as_deref()
    }
}

impl DesktopInputBackend for PortalRemoteDesktopBackend {
    fn tier(&self) -> DesktopInputTier {
        match &self.transport {
            PortalTransport::Eis(_) => DesktopInputTier::PortalRemoteDesktopEis,
            PortalTransport::DbusNotify { .. } => DesktopInputTier::PortalRemoteDesktopDbus,
        }
    }

    fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.update_displays(displays),
            PortalTransport::DbusNotify {
                displays: saved, ..
            } => {
                if !displays.is_empty() {
                    *saved = displays.to_vec();
                }
            }
        }
    }

    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.motion_absolute(display_id, norm_x, norm_y),
            PortalTransport::DbusNotify {
                streams, displays, ..
            } => {
                let Some(stream) = select_portal_remote_stream(streams, displays, display_id)
                else {
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        display_id,
                        "skipping RemoteDesktop NotifyPointerMotionAbsolute because no valid non-zero ScreenCast stream_id is available"
                    );
                    return Err(
                        "RemoteDesktop DBus fallback has no valid non-zero ScreenCast stream_id"
                            .to_owned(),
                    );
                };
                let stream_id = stream.stream_id;
                let w = stream.width.max(1);
                let h = stream.height.max(1);
                // xdg-desktop-portal `check_position` enforces strict `0 <= x < width` and
                // `0 <= y < height`, so clamp normalized 1.0 slightly below the exclusive upper bound.
                let max_x = (f64::from(w) - 1e-3).max(0.0);
                let max_y = (f64::from(h) - 1e-3).max(0.0);
                let x = (f64::from(clamp_norm_coord(norm_x)) * f64::from(w)).clamp(0.0, max_x);
                let y = (f64::from(clamp_norm_coord(norm_y)) * f64::from(h)).clamp(0.0, max_y);
                let conn = &self.conn;
                let session: ObjectPath<'_> = self.session_handle.as_ref();
                self.rt.block_on(async {
                    let proxy = build_rd_proxy_async(conn).await?;
                    let opts: HashMap<&str, Value<'_>> = HashMap::new();
                    proxy
                        .call::<_, _, ()>(
                            "NotifyPointerMotionAbsolute",
                            &(session, opts, stream_id, x, y),
                        )
                        .await
                        .map_err(|e| format!("NotifyPointerMotionAbsolute failed: {e}"))
                })
            }
        }
    }

    fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.motion_relative(dx, dy),
            PortalTransport::DbusNotify { .. } => {
                let conn = &self.conn;
                let session: ObjectPath<'_> = self.session_handle.as_ref();
                self.rt.block_on(async {
                    let proxy = build_rd_proxy_async(conn).await?;
                    let opts: HashMap<&str, Value<'_>> = HashMap::new();
                    proxy
                        .call::<_, _, ()>(
                            "NotifyPointerMotion",
                            &(session, opts, f64::from(dx), f64::from(dy)),
                        )
                        .await
                        .map_err(|e| format!("NotifyPointerMotion failed: {e}"))
                })
            }
        }
    }

    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.pointer_button(evdev_button, pressed),
            PortalTransport::DbusNotify { pressed: state, .. } => {
                state.record_button(evdev_button, pressed);
                let conn = &self.conn;
                let session: ObjectPath<'_> = self.session_handle.as_ref();
                let st = if pressed { 1u32 } else { 0u32 };
                self.rt.block_on(async {
                    let proxy = build_rd_proxy_async(conn).await?;
                    let opts: HashMap<&str, Value<'_>> = HashMap::new();
                    proxy
                        .call::<_, _, ()>(
                            "NotifyPointerButton",
                            &(session, opts, evdev_button as i32, st),
                        )
                        .await
                        .map_err(|e| format!("NotifyPointerButton failed: {e}"))
                })
            }
        }
    }

    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.pointer_scroll(dx, dy),
            PortalTransport::DbusNotify { scroll_acc, .. } => {
                let emit_h = dx.is_finite() && dx.abs() > f32::EPSILON;
                let emit_v = dy.is_finite() && dy.abs() > f32::EPSILON;
                if !emit_h && !emit_v {
                    return Ok(());
                }
                // Portal NotifyPointerAxisDiscrete follows Wayland sign convention:
                // axis 0 = vertical (positive steps = DOWN), axis 1 = horizontal (positive = RIGHT).
                let (steps_x, steps_y) = scroll_acc.take_steps(
                    if emit_h { f64::from(dx) } else { 0.0 },
                    if emit_v { -f64::from(dy) } else { 0.0 },
                );
                if steps_x == 0 && steps_y == 0 {
                    return Ok(());
                }
                let conn = &self.conn;
                let session: ObjectPath<'_> = self.session_handle.as_ref();
                self.rt.block_on(async {
                    let proxy = build_rd_proxy_async(conn).await?;
                    if steps_y != 0 {
                        let opts: HashMap<&str, Value<'_>> = HashMap::new();
                        proxy
                            .call::<_, _, ()>(
                                "NotifyPointerAxisDiscrete",
                                &(session.clone(), opts, PORTAL_AXIS_VERTICAL, steps_y),
                            )
                            .await
                            .map_err(|e| format!("NotifyPointerAxisDiscrete(V) failed: {e}"))?;
                    }
                    if steps_x != 0 {
                        let opts: HashMap<&str, Value<'_>> = HashMap::new();
                        proxy
                            .call::<_, _, ()>(
                                "NotifyPointerAxisDiscrete",
                                &(session, opts, PORTAL_AXIS_HORIZONTAL, steps_x),
                            )
                            .await
                            .map_err(|e| format!("NotifyPointerAxisDiscrete(H) failed: {e}"))?;
                    }
                    Ok(())
                })
            }
        }
    }

    fn key(&mut self, evdev_key: u16, pressed: bool) -> Result<(), String> {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.key(evdev_key, pressed),
            PortalTransport::DbusNotify { pressed: state, .. } => {
                let _ = state.record_key(evdev_key, pressed);
                let conn = &self.conn;
                let session: ObjectPath<'_> = self.session_handle.as_ref();
                let st = if pressed { 1u32 } else { 0u32 };
                self.rt.block_on(async {
                    let proxy = build_rd_proxy_async(conn).await?;
                    let opts: HashMap<&str, Value<'_>> = HashMap::new();
                    proxy
                        .call::<_, _, ()>(
                            "NotifyKeyboardKeycode",
                            &(session, opts, i32::from(evdev_key), st),
                        )
                        .await
                        .map_err(|e| format!("NotifyKeyboardKeycode failed: {e}"))
                })
            }
        }
    }

    fn release_all(&mut self) -> Result<(), String> {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.release_all(),
            PortalTransport::DbusNotify {
                pressed: state,
                scroll_acc,
                ..
            } => {
                scroll_acc.reset();
                let (buttons, keys) = state.take_all_pressed();
                if buttons.is_empty() && keys.is_empty() {
                    return Ok(());
                }
                let conn = &self.conn;
                let session: ObjectPath<'_> = self.session_handle.as_ref();
                self.rt.block_on(async {
                    let proxy = build_rd_proxy_async(conn).await?;
                    for btn in buttons {
                        let opts: HashMap<&str, Value<'_>> = HashMap::new();
                        let _ = proxy
                            .call::<_, _, ()>(
                                "NotifyPointerButton",
                                &(session.clone(), opts, btn as i32, 0u32),
                            )
                            .await;
                    }
                    for k in keys {
                        let opts: HashMap<&str, Value<'_>> = HashMap::new();
                        let _ = proxy
                            .call::<_, _, ()>(
                                "NotifyKeyboardKeycode",
                                &(session.clone(), opts, i32::from(k), 0u32),
                            )
                            .await;
                    }
                    Ok(())
                })
            }
        }
    }
}

impl Drop for PortalRemoteDesktopBackend {
    fn drop(&mut self) {
        let _ = self.release_all();
        self.rt
            .block_on(close_portal_session_async(&self.conn, &self.session_handle));
    }
}
