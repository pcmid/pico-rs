use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::time::Duration;

use pico_ipc::time::MonotonicNs;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Structure, Value};

use crate::desktop_capture::{
    DesktopCaptureError, call_portal_request_with_presubscribe, portal_request_path_for_sender,
    select_portal_cursor_mode,
};

use super::portal::{PortalBusTarget, PortalVirtualSessionEntry, PortalWorkerCmd};
use super::types::{PORTAL_SOURCE_TYPE_VIRTUAL, VirtualDisplayError};

pub(super) async fn run_portal_worker_loop(
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<PortalWorkerCmd>,
    bus_target: PortalBusTarget,
    paint_cursors: bool,
    has_cursor_observer: bool,
    non_interactive_timeout: Duration,
    start_timeout: Duration,
) {
    let mut cached_conn: Option<zbus::Connection> = None;

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            PortalWorkerCmd::Create {
                fallback_w,
                fallback_h,
                fallback_x,
                fallback_y,
                refresh_hz,
                reply,
            } => {
                let conn_res = match cached_conn.clone() {
                    Some(c) => Ok(c),
                    None => match connect_portal_bus(&bus_target, non_interactive_timeout).await {
                        Ok(c) => {
                            cached_conn = Some(c.clone());
                            Ok(c)
                        }
                        Err(e) => Err(e),
                    },
                };
                let active_conn = conn_res.as_ref().ok().cloned();
                let res = match conn_res {
                    Ok(conn) => {
                        let created = open_portal_virtual_screencast_on_conn(
                            &conn,
                            paint_cursors,
                            has_cursor_observer,
                            non_interactive_timeout,
                            start_timeout,
                            fallback_w,
                            fallback_h,
                            fallback_x,
                            fallback_y,
                            refresh_hz,
                        )
                        .await;
                        if let Err(VirtualDisplayError::Portal(_)) = &created {
                            // Clear cached D-Bus connection so transport/bus restarts recover
                            // cleanly on the next request instead of pinning a dead socket.
                            cached_conn = None;
                        }
                        created
                    }
                    Err(e) => {
                        cached_conn = None;
                        Err(e)
                    }
                };
                if let Err(unsent) = reply.send(res)
                    && let Ok(entry) = unsent.0
                {
                    let PortalVirtualSessionEntry {
                        session_handle,
                        node_id,
                        pw_fd,
                        ..
                    } = entry;
                    drop(pw_fd);
                    if let Some(conn) = active_conn.as_ref() {
                        if !close_portal_session_on_conn(conn, &session_handle).await {
                            cached_conn = None;
                        }
                    } else if let Ok(conn) =
                        connect_portal_bus(&bus_target, non_interactive_timeout).await
                    {
                        let _ = close_portal_session_on_conn(&conn, &session_handle).await;
                    }
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        node_id,
                        session = %session_handle,
                        "caller timed out before receiving Portal virtual display; closed orphaned Portal session"
                    );
                }
            }
            PortalWorkerCmd::Close {
                session_handle,
                reply,
            } => {
                if cached_conn.is_none()
                    && let Ok(c) = connect_portal_bus(&bus_target, non_interactive_timeout).await
                {
                    cached_conn = Some(c);
                }
                if let Some(conn) = cached_conn.as_ref()
                    && !close_portal_session_on_conn(conn, &session_handle).await
                {
                    cached_conn = None;
                }
                let _ = reply.send(());
            }
            PortalWorkerCmd::Shutdown => break,
        }
    }
}

async fn connect_portal_bus(
    bus_target: &PortalBusTarget,
    method_timeout: Duration,
) -> Result<zbus::Connection, VirtualDisplayError> {
    let builder = match bus_target {
        PortalBusTarget::SessionBus => zbus::connection::Builder::session()
            .map_err(|e| VirtualDisplayError::Portal(format!("session bus builder failed: {e}")))?,
        PortalBusTarget::CustomAddress(addr) => zbus::connection::Builder::address(addr.as_str())
            .map_err(|e| {
            VirtualDisplayError::Portal(format!("custom bus address invalid: {e}"))
        })?,
    };
    builder
        .method_timeout(method_timeout)
        .build()
        .await
        .map_err(|e| VirtualDisplayError::Portal(format!("failed to connect to D-Bus: {e}")))
}

async fn close_portal_session_on_conn(
    conn: &zbus::Connection,
    session_handle: &OwnedObjectPath,
) -> bool {
    let builder = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .cache_properties(zbus::proxy::CacheProperties::No);
    if let Ok(builder) = builder.destination("org.freedesktop.portal.Desktop")
        && let Ok(builder) = builder.path(session_handle.as_str())
        && let Ok(builder) = builder.interface("org.freedesktop.portal.Session")
        && let Ok(proxy) = builder.build().await
    {
        return proxy.call::<_, _, ()>("Close", &()).await.is_ok();
    }
    false
}

fn make_portal_token(prefix: &str) -> String {
    let nanos = MonotonicNs::now().as_ns();
    format!("{prefix}_{}_{}", std::process::id(), nanos)
}

fn parse_i32_pair_from_owned_value(val: &OwnedValue) -> Option<(i32, i32)> {
    if let Ok((a, b)) = <(i32, i32)>::try_from(val.try_clone().ok()?) {
        return Some((a, b));
    }
    if let Ok((a, b)) = <(u32, u32)>::try_from(val.try_clone().ok()?) {
        return Some((i32::try_from(a).ok()?, i32::try_from(b).ok()?));
    }
    if let Ok(s) = val.downcast_ref::<Structure<'_>>() {
        let fields = s.fields();
        if fields.len() == 2 {
            let a = i32::try_from(&fields[0]).ok().or_else(|| {
                u32::try_from(&fields[0])
                    .ok()
                    .and_then(|v| i32::try_from(v).ok())
            })?;
            let b = i32::try_from(&fields[1]).ok().or_else(|| {
                u32::try_from(&fields[1])
                    .ok()
                    .and_then(|v| i32::try_from(v).ok())
            })?;
            return Some((a, b));
        }
    }
    None
}

/// Extract `(width, height, origin_x, origin_y)` from XDG ScreenCast `Start` stream properties.
pub fn parse_portal_virtual_stream_geometry(
    props: &HashMap<String, OwnedValue>,
    fallback_w: u32,
    fallback_h: u32,
    fallback_x: i32,
    fallback_y: i32,
) -> (u32, u32, i32, i32) {
    let (w, h) = props
        .get("size")
        .and_then(parse_i32_pair_from_owned_value)
        .filter(|&(w, h)| w > 0 && h > 0)
        .map_or((fallback_w, fallback_h), |(w, h)| (w as u32, h as u32));
    let (ox, oy) = props
        .get("position")
        .and_then(parse_i32_pair_from_owned_value)
        .unwrap_or((fallback_x, fallback_y));
    (w, h, ox, oy)
}

#[allow(clippy::too_many_arguments)]
async fn open_portal_virtual_screencast_on_conn(
    conn: &zbus::Connection,
    paint_cursors: bool,
    has_cursor_observer: bool,
    non_interactive_timeout: Duration,
    start_timeout: Duration,
    fallback_w: u32,
    fallback_h: u32,
    fallback_x: i32,
    fallback_y: i32,
    refresh_hz: u32,
) -> Result<PortalVirtualSessionEntry, VirtualDisplayError> {
    let sc = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination("org.freedesktop.portal.Desktop")
        .map_err(|e| VirtualDisplayError::Portal(e.to_string()))?
        .path("/org/freedesktop/portal/desktop")
        .map_err(|e| VirtualDisplayError::Portal(e.to_string()))?
        .interface("org.freedesktop.portal.ScreenCast")
        .map_err(|e| VirtualDisplayError::Portal(e.to_string()))?
        .build()
        .await
        .map_err(|e| {
            VirtualDisplayError::Portal(format!("failed to create ScreenCast proxy: {e}"))
        })?;

    let available_source_types = sc
        .get_property::<u32>("AvailableSourceTypes")
        .await
        .map_err(|e| {
            VirtualDisplayError::Portal(format!("failed to query AvailableSourceTypes: {e}"))
        })?;
    if (available_source_types & PORTAL_SOURCE_TYPE_VIRTUAL) == 0 {
        return Err(VirtualDisplayError::Unsupported);
    }

    let unique = conn
        .unique_name()
        .ok_or_else(|| {
            VirtualDisplayError::Portal("D-Bus connection has no unique name".to_owned())
        })?
        .as_str()
        .to_owned();

    // 1) CreateSession
    let create_req_tok = make_portal_token("pico_vd_create");
    let session_tok = make_portal_token("pico_vd_sess");
    let create_req_path = portal_request_path_for_sender(&unique, &create_req_tok);
    let create_res = call_portal_request_with_presubscribe(
        conn,
        Some("org.freedesktop.portal.Desktop"),
        &create_req_path,
        non_interactive_timeout,
        || async {
            let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
            opts.insert("handle_token", Value::from(create_req_tok.as_str()));
            opts.insert("session_handle_token", Value::from(session_tok.as_str()));
            sc.call("CreateSession", &(opts,))
                .await
                .map_err(|e| DesktopCaptureError::Portal(format!("CreateSession failed: {e}")))
        },
    )
    .await
    .map_err(|e| VirtualDisplayError::Portal(e.to_string()))?;

    let session_str: String = create_res
        .get("session_handle")
        .and_then(|v| v.downcast_ref::<String>().ok())
        .ok_or_else(|| {
            VirtualDisplayError::Portal("CreateSession returned no session_handle".to_owned())
        })?;
    let session_handle = OwnedObjectPath::try_from(session_str)
        .map_err(|e| VirtualDisplayError::Portal(format!("invalid session_handle: {e}")))?;

    let available_cursor_modes = sc
        .get_property::<u32>("AvailableCursorModes")
        .await
        .unwrap_or(2u32);
    let selected_cursor_mode =
        select_portal_cursor_mode(available_cursor_modes, paint_cursors, has_cursor_observer);

    // Steps 2..4 run with rollback on any error so we never leak an open Portal session.
    let setup_result: Result<PortalVirtualSessionEntry, VirtualDisplayError> = async {
        // 2) SelectSources with types = 4 (VIRTUAL)
        let sel_req_tok = make_portal_token("pico_vd_sel");
        let sel_req_path = portal_request_path_for_sender(&unique, &sel_req_tok);
        let _ = call_portal_request_with_presubscribe(
            conn,
            Some("org.freedesktop.portal.Desktop"),
            &sel_req_path,
            non_interactive_timeout,
            || async {
                let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
                opts.insert("handle_token", Value::from(sel_req_tok.as_str()));
                opts.insert("types", Value::from(PORTAL_SOURCE_TYPE_VIRTUAL));
                opts.insert("multiple", Value::from(false));
                opts.insert("cursor_mode", Value::from(selected_cursor_mode));
                opts.insert("persist_mode", Value::from(0u32));
                sc.call("SelectSources", &(&session_handle, opts))
                    .await
                    .map_err(|e| DesktopCaptureError::Portal(format!("SelectSources failed: {e}")))
            },
        )
        .await
        .map_err(|e| VirtualDisplayError::Portal(e.to_string()))?;

        // 3) Start -> compositor allocates dynamic virtual output + PipeWire node_id
        let start_req_tok = make_portal_token("pico_vd_start");
        let start_req_path = portal_request_path_for_sender(&unique, &start_req_tok);
        let start_res = call_portal_request_with_presubscribe(
            conn,
            Some("org.freedesktop.portal.Desktop"),
            &start_req_path,
            start_timeout,
            || async {
                let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
                opts.insert("handle_token", Value::from(start_req_tok.as_str()));
                sc.call("Start", &(&session_handle, "", opts))
                    .await
                    .map_err(|e| DesktopCaptureError::Portal(format!("Start failed: {e}")))
            },
        )
        .await
        .map_err(|e| VirtualDisplayError::Portal(e.to_string()))?;

        let streams: Vec<(u32, HashMap<String, OwnedValue>)> = start_res
            .get("streams")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(v).ok())
            .ok_or_else(|| {
                VirtualDisplayError::Portal(
                    "Portal Start returned no valid streams list".to_owned(),
                )
            })?;
        let (node_id, stream_props) = streams.first().ok_or_else(|| {
            VirtualDisplayError::Portal("Portal Start returned empty streams list".to_owned())
        })?;
        let (width, height, origin_x, origin_y) = parse_portal_virtual_stream_geometry(
            stream_props,
            fallback_w,
            fallback_h,
            fallback_x,
            fallback_y,
        );

        // 4) OpenPipeWireRemote -> acquire FD for zero-copy XdgPortalPipeWireBackend
        let open_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let zfd: zbus::zvariant::OwnedFd = sc
            .call("OpenPipeWireRemote", &(&session_handle, open_opts))
            .await
            .map_err(|e| VirtualDisplayError::Portal(format!("OpenPipeWireRemote failed: {e}")))?;
        let pw_fd: OwnedFd = zfd.into();

        Ok(PortalVirtualSessionEntry {
            session_handle: session_handle.clone(),
            node_id: *node_id,
            pw_fd,
            width,
            height,
            refresh_hz,
            origin_x,
            origin_y,
        })
    }
    .await;

    if setup_result.is_err() {
        let _ = close_portal_session_on_conn(conn, &session_handle).await;
    }
    setup_result
}
