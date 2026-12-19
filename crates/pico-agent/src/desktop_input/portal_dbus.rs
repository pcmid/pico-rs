use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Structure, Value};

use super::types::DisplayTargetGeometry;
use crate::desktop_capture::portal_request_path_for_sender;

pub(super) const PORTAL_RD_NON_INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const PORTAL_RD_START_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) const PORTAL_SCREENCAST_SOURCE_MONITOR: u32 = 1;
pub(super) const PORTAL_AXIS_VERTICAL: u32 = 0;
pub(super) const PORTAL_AXIS_HORIZONTAL: u32 = 1;

static PORTAL_RD_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_portal_rd_token_id() -> u64 {
    PORTAL_RD_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Debug)]
pub(super) struct PortalRemoteStreamTarget {
    pub(super) stream_id: u32,
    pub(super) mapping_id: Option<String>,
    pub(super) origin_x: i32,
    pub(super) origin_y: i32,
    pub(super) width: u32,
    pub(super) height: u32,
}

pub(super) async fn connect_portal_bus_async(
    bus_address: Option<&str>,
    method_timeout: Duration,
) -> Result<zbus::Connection, String> {
    let builder = match bus_address {
        Some(addr) => zbus::connection::Builder::address(addr)
            .map_err(|e| format!("invalid custom DBus address: {e}"))?,
        None => zbus::connection::Builder::session()
            .map_err(|e| format!("failed to build DBus session connection: {e}"))?,
    };
    builder
        .method_timeout(method_timeout)
        .build()
        .await
        .map_err(|e| format!("failed to connect to session DBus: {e}"))
}

pub(super) async fn build_rd_proxy_async(
    conn: &zbus::Connection,
) -> Result<zbus::Proxy<'_>, String> {
    zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination("org.freedesktop.portal.Desktop")
        .map_err(|e| format!("failed to build RemoteDesktop proxy: {e}"))?
        .path("/org/freedesktop/portal/desktop")
        .map_err(|e| format!("failed to build RemoteDesktop proxy: {e}"))?
        .interface("org.freedesktop.portal.RemoteDesktop")
        .map_err(|e| format!("failed to build RemoteDesktop proxy: {e}"))?
        .build()
        .await
        .map_err(|e| format!("failed to build RemoteDesktop proxy: {e}"))
}

pub(super) async fn build_sc_proxy_async(
    conn: &zbus::Connection,
) -> Result<zbus::Proxy<'_>, String> {
    zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination("org.freedesktop.portal.Desktop")
        .map_err(|e| format!("failed to build ScreenCast proxy: {e}"))?
        .path("/org/freedesktop/portal/desktop")
        .map_err(|e| format!("failed to build ScreenCast proxy: {e}"))?
        .interface("org.freedesktop.portal.ScreenCast")
        .map_err(|e| format!("failed to build ScreenCast proxy: {e}"))?
        .build()
        .await
        .map_err(|e| format!("failed to build ScreenCast proxy: {e}"))
}

pub(super) async fn create_rd_session_async(
    conn: &zbus::Connection,
    rd_proxy: &zbus::Proxy<'_>,
    unique_name: &str,
    pid: u32,
    seq: u64,
    timeout: Duration,
    cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
) -> Result<OwnedObjectPath, String> {
    let create_token = format!("pico_rd_create_{pid}_{seq}");
    let session_token = format!("pico_rd_sess_{pid}_{seq}");
    let create_req_path = portal_request_path_for_sender(unique_name, &create_token);
    let create_results =
        call_portal_request_cancellable(conn, &create_req_path, timeout, cancel_rx, || async {
            let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
            create_opts.insert("handle_token", Value::from(create_token.as_str()));
            create_opts.insert("session_handle_token", Value::from(session_token.as_str()));
            rd_proxy
                .call::<_, _, OwnedObjectPath>("CreateSession", &(create_opts,))
                .await
                .map_err(|e| format!("RemoteDesktop.CreateSession failed: {e}"))
        })
        .await?;
    extract_portal_session_handle(&create_results)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn select_rd_devices_async(
    conn: &zbus::Connection,
    rd_proxy: &zbus::Proxy<'_>,
    session_path: &ObjectPath<'_>,
    unique_name: &str,
    pid: u32,
    seq: u64,
    restore_token: Option<&str>,
    timeout: Duration,
    cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
) -> Result<(), String> {
    let select_token = format!("pico_rd_select_{pid}_{seq}");
    let select_req_path = portal_request_path_for_sender(unique_name, &select_token);
    let _ = call_portal_request_cancellable(conn, &select_req_path, timeout, cancel_rx, || async {
        let mut select_opts: HashMap<&str, Value<'_>> = HashMap::new();
        select_opts.insert("handle_token", Value::from(select_token.as_str()));
        select_opts.insert("types", Value::from(3u32));
        select_opts.insert("persist_mode", Value::from(2u32));
        if let Some(tok) = restore_token
            && !tok.is_empty()
        {
            select_opts.insert("restore_token", Value::from(tok));
        }
        rd_proxy
            .call::<_, _, OwnedObjectPath>("SelectDevices", &(session_path.clone(), select_opts))
            .await
            .map_err(|e| format!("RemoteDesktop.SelectDevices failed: {e}"))
    })
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn start_rd_session_async(
    conn: &zbus::Connection,
    rd_proxy: &zbus::Proxy<'_>,
    session_path: &ObjectPath<'_>,
    unique_name: &str,
    pid: u32,
    seq: u64,
    timeout: Duration,
    cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
) -> Result<HashMap<String, OwnedValue>, String> {
    let start_token = format!("pico_rd_start_{pid}_{seq}");
    let start_req_path = portal_request_path_for_sender(unique_name, &start_token);
    call_portal_request_cancellable(conn, &start_req_path, timeout, cancel_rx, || async {
        let mut start_opts: HashMap<&str, Value<'_>> = HashMap::new();
        start_opts.insert("handle_token", Value::from(start_token.as_str()));
        rd_proxy
            .call::<_, _, OwnedObjectPath>("Start", &(session_path.clone(), "", start_opts))
            .await
            .map_err(|e| format!("RemoteDesktop.Start failed: {e}"))
    })
    .await
}

pub(super) async fn close_portal_session_async(
    conn: &zbus::Connection,
    session_handle: &OwnedObjectPath,
) {
    let builder = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .cache_properties(zbus::proxy::CacheProperties::No);
    if let Ok(builder) = builder.destination("org.freedesktop.portal.Desktop")
        && let Ok(builder) = builder.path(session_handle.as_str())
        && let Ok(builder) = builder.interface("org.freedesktop.portal.Session")
        && let Ok(proxy) = builder.build().await
    {
        let _ = tokio::time::timeout(Duration::from_secs(2), proxy.call::<_, _, ()>("Close", &()))
            .await;
    }
}

fn extract_portal_session_handle(
    results: &HashMap<String, OwnedValue>,
) -> Result<OwnedObjectPath, String> {
    let raw = results
        .get("session_handle")
        .ok_or_else(|| "RemoteDesktop.CreateSession response missing session_handle".to_owned())?;
    if let Ok(p) = OwnedObjectPath::try_from(raw.clone()) {
        return Ok(p);
    }
    if let Ok(s) = <&str>::try_from(raw) {
        return OwnedObjectPath::try_from(s.to_owned())
            .map_err(|e| format!("invalid RemoteDesktop session_handle path: {e}"));
    }
    Err("RemoteDesktop.CreateSession session_handle has unexpected D-Bus type".to_owned())
}

fn parse_i32_pair_val(val: &OwnedValue) -> Option<(i32, i32)> {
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

pub(super) fn parse_portal_remote_streams(
    results: &HashMap<String, OwnedValue>,
) -> Vec<PortalRemoteStreamTarget> {
    let Some(raw_streams) = results
        .get("streams")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(v).ok())
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (node_id, props) in raw_streams {
        if node_id == 0 {
            tracing::warn!(target: super::LOG_TARGET, "ignoring invalid zero PipeWire stream_id from RemoteDesktop.Start");
            continue;
        }
        let Some((w, h)) = props
            .get("size")
            .and_then(parse_i32_pair_val)
            .filter(|&(w, h)| w > 0 && h > 0)
        else {
            tracing::warn!(
                target: super::LOG_TARGET,
                stream_id = node_id,
                "ignoring RemoteDesktop ScreenCast stream missing valid positive size metadata"
            );
            continue;
        };
        let (width, height) = (w as u32, h as u32);
        let (origin_x, origin_y) = props
            .get("position")
            .and_then(parse_i32_pair_val)
            .unwrap_or((0, 0));
        let mapping_id = props
            .get("mapping_id")
            .or_else(|| props.get("id"))
            .and_then(|v| <&str>::try_from(v).ok())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        out.push(PortalRemoteStreamTarget {
            stream_id: node_id,
            mapping_id,
            origin_x,
            origin_y,
            width,
            height,
        });
    }
    out
}

pub(super) fn select_portal_remote_stream<'a>(
    streams: &'a [PortalRemoteStreamTarget],
    displays: &[DisplayTargetGeometry],
    display_id: &str,
) -> Option<&'a PortalRemoteStreamTarget> {
    if streams.is_empty() {
        return None;
    }
    let target_display = displays
        .iter()
        .find(|d| d.display_id == display_id || d.connector_name == display_id);
    streams
        .iter()
        .find(|s| s.stream_id != 0 && s.mapping_id.as_deref() == Some(display_id))
        .or_else(|| {
            target_display
                .filter(|d| !d.connector_name.is_empty())
                .and_then(|d| {
                    streams.iter().find(|s| {
                        s.stream_id != 0
                            && s.mapping_id.as_deref() == Some(d.connector_name.as_str())
                    })
                })
        })
        .or_else(|| {
            target_display.and_then(|d| {
                streams.iter().find(|s| {
                    s.stream_id != 0
                        && s.origin_x == d.origin_x
                        && s.origin_y == d.origin_y
                        && s.width == d.width
                        && s.height == d.height
                })
            })
        })
        .or_else(|| {
            target_display.and_then(|d| {
                streams.iter().find(|s| {
                    s.stream_id != 0 && s.origin_x == d.origin_x && s.origin_y == d.origin_y
                })
            })
        })
        .or_else(|| {
            displays
                .iter()
                .position(|d| d.display_id == display_id)
                .and_then(|idx| streams.get(idx))
                .filter(|s| s.stream_id != 0)
        })
        .or_else(|| {
            display_id
                .strip_prefix("pico_phys_")
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|idx| streams.get(idx))
                .filter(|s| s.stream_id != 0)
        })
        .or_else(|| streams.iter().find(|s| s.stream_id != 0))
}

async fn next_signal_msg(stream: &mut zbus::proxy::SignalStream<'_>) -> Option<zbus::Message> {
    use zbus::export::futures_core::Stream as _;
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await
}

pub(super) async fn wait_cancelled(
    cancel_rx: &mut Option<&mut tokio::sync::watch::Receiver<bool>>,
) {
    match cancel_rx {
        Some(rx) => {
            if *rx.borrow() {
                return;
            }
            while rx.changed().await.is_ok() {
                if *rx.borrow() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        }
        None => std::future::pending::<()>().await,
    }
}

pub(super) async fn call_portal_request_cancellable<F, Fut>(
    conn: &zbus::Connection,
    expected_req_path: &str,
    timeout: Duration,
    mut cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
    invoke: F,
) -> Result<HashMap<String, OwnedValue>, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<OwnedObjectPath, String>>,
{
    if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
        return Err("Portal Request cancelled before invocation".to_owned());
    }

    // Single shared deadline spanning proxy setup, signal subscription, method invocation, and
    // Response wait so total blocking never doubles past `timeout`.
    let deadline = tokio::time::Instant::now() + timeout;

    let req_proxy = tokio::select! {
        res = async {
            zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
                .cache_properties(zbus::proxy::CacheProperties::No)
                .destination("org.freedesktop.portal.Desktop")
                .map_err(|e| format!("failed to build Portal Request proxy {expected_req_path}: {e}"))?
                .path(expected_req_path)
                .map_err(|e| format!("invalid Portal Request path {expected_req_path}: {e}"))?
                .interface("org.freedesktop.portal.Request")
                .map_err(|e| format!("failed to build Portal Request interface: {e}"))?
                .build()
                .await
                .map_err(|e| format!("failed to create Portal Request proxy {expected_req_path}: {e}"))
        } => res?,
        () = wait_cancelled(&mut cancel_rx) => {
            return Err(format!("Portal Request cancelled while creating proxy ({expected_req_path})"));
        }
        () = tokio::time::sleep_until(deadline) => {
            return Err(format!("timed out creating Portal Request proxy ({timeout:?}, path={expected_req_path})"));
        }
    };
    let mut pre_signals = tokio::select! {
        res = req_proxy.receive_signal("Response") => {
            res.map_err(|e| format!("failed to pre-subscribe Portal Response listener: {e}"))?
        }
        () = wait_cancelled(&mut cancel_rx) => {
            return Err(format!("Portal Request cancelled while subscribing Response ({expected_req_path})"));
        }
        () = tokio::time::sleep_until(deadline) => {
            return Err(format!("timed out subscribing Portal Response listener ({timeout:?}, path={expected_req_path})"));
        }
    };

    let actual_path = tokio::select! {
        res = invoke() => res?,
        () = wait_cancelled(&mut cancel_rx) => {
            return Err(format!("Portal Request cancelled while invoking ({expected_req_path})"));
        }
        () = tokio::time::sleep_until(deadline) => {
            return Err(format!("timed out invoking Portal Request ({timeout:?}, path={expected_req_path})"));
        }
    };

    let msg_opt = if actual_path.as_str() == expected_req_path {
        tokio::select! {
            msg = next_signal_msg(&mut pre_signals) => msg,
            () = wait_cancelled(&mut cancel_rx) => {
                return Err(format!("Portal Request cancelled while awaiting Response ({expected_req_path})"));
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(format!("timed out waiting for Portal Request Response ({timeout:?}, path={expected_req_path})"));
            }
        }
    } else {
        let alt_proxy = tokio::select! {
            res = async {
                zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
                    .cache_properties(zbus::proxy::CacheProperties::No)
                    .destination("org.freedesktop.portal.Desktop")
                    .map_err(|e| format!("failed to build alt Portal Request proxy: {e}"))?
                    .path(actual_path.as_str())
                    .map_err(|e| format!("invalid alt Portal Request path: {e}"))?
                    .interface("org.freedesktop.portal.Request")
                    .map_err(|e| format!("failed to build alt Portal Request interface: {e}"))?
                    .build()
                    .await
                    .map_err(|e| format!("failed to create alt Portal Request proxy: {e}"))
            } => res?,
            () = wait_cancelled(&mut cancel_rx) => {
                return Err(format!("Portal Request cancelled while creating alt proxy ({actual_path})"));
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(format!("timed out creating alt Portal Request proxy ({timeout:?}, actual={actual_path})"));
            }
        };
        let mut alt_signals = tokio::select! {
            res = alt_proxy.receive_signal("Response") => {
                res.map_err(|e| format!("failed to subscribe alt Portal Response listener: {e}"))?
            }
            () = wait_cancelled(&mut cancel_rx) => {
                return Err(format!("Portal Request cancelled while subscribing alt Response ({actual_path})"));
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(format!("timed out subscribing alt Portal Response listener ({timeout:?}, actual={actual_path})"));
            }
        };
        tokio::select! {
            msg = next_signal_msg(&mut pre_signals) => msg,
            msg = next_signal_msg(&mut alt_signals) => msg,
            () = wait_cancelled(&mut cancel_rx) => {
                return Err(format!("Portal Request cancelled while awaiting Response ({actual_path})"));
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(format!("timed out waiting for Portal Request Response ({timeout:?}, actual={actual_path})"));
            }
        }
    };

    let Some(msg) = msg_opt else {
        return Err("Portal Request signal stream ended before Response".to_owned());
    };
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg
        .body()
        .deserialize()
        .map_err(|e| format!("failed to decode Portal Response body: {e}"))?;
    if code != 0 {
        return Err(format!(
            "Portal Request rejected or cancelled (code={code})"
        ));
    }
    Ok(results)
}
