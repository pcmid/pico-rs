use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pico_ipc::time::MonotonicNs;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use super::types::{DesktopCaptureError, RestoreTokenStore};

// =============================================================================
// 第三优先级：XDG Desktop Portal `ScreenCast` (`zbus`) + PipeWire (`pipewire 0.10`)
// =============================================================================

/// 维持创建 XDG Desktop Portal `ScreenCast` 会话的**原 `zbus::Connection`** 存活，
/// 并在 `Drop` 时在同一条 D-Bus 连接（同一 `unique_name` 发送者）上调用 `org.freedesktop.portal.Session.Close`，
/// 彻底避免建连线程提前销毁原 D-Bus 连接导致会话异常中断或跨连接 `Session.Close` 失败。
pub(super) struct PortalSessionGuard {
    close_tx: Option<tokio::sync::oneshot::Sender<()>>,
    closed_rx: Option<mpsc::Receiver<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for PortalSessionGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.close_tx.take() {
            let _ = tx.send(());
        }
        let closed_in_time = self
            .closed_rx
            .take()
            .is_some_and(|rx| rx.recv_timeout(Duration::from_millis(2500)).is_ok());
        if closed_in_time && let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(super) struct PortalSessionInfo {
    pub(super) guard: PortalSessionGuard,
    pub(super) node_id: u32,
    pub(super) pw_fd: OwnedFd,
}

/// Portal 非交互步骤（`CreateSession` / `SelectSources`）等待 `Request::Response` 的超时保护。
const PORTAL_NON_INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// Portal 可能弹窗的交互步骤（`Start`）等待 `Request::Response` 的超时保护。
const PORTAL_INTERACTIVE_START_TIMEOUT: Duration = Duration::from_secs(60);

/// Select a single valid XDG ScreenCast `cursor_mode` supported by `available_modes`
/// (`1 = Hidden`, `2 = Embedded`, `4 = Metadata`) aligned with `paint_cursors` and cursor observation.
pub const fn select_portal_cursor_mode(
    available_modes: u32,
    paint_cursors: bool,
    has_cursor_observer: bool,
) -> u32 {
    const HIDDEN: u32 = 1;
    const EMBEDDED: u32 = 2;
    const METADATA: u32 = 4;

    if !paint_cursors {
        if has_cursor_observer && (available_modes & METADATA) != 0 {
            return METADATA;
        }
        if (available_modes & HIDDEN) != 0 {
            return HIDDEN;
        }
        if (available_modes & METADATA) != 0 {
            return METADATA;
        }
        return EMBEDDED;
    }

    // `paint_cursors == true`: keep cursor embedded in the video stream so physical mouse
    // never disappears when the headset is not rendering an overlay cursor.
    if (available_modes & EMBEDDED) != 0 {
        return EMBEDDED;
    }
    if has_cursor_observer && (available_modes & METADATA) != 0 {
        return METADATA;
    }
    if (available_modes & HIDDEN) != 0 {
        return HIDDEN;
    }
    EMBEDDED
}

pub(super) fn open_portal_screencast_session(
    paint_cursors: bool,
    has_cursor_observer: bool,
    token_store: Option<&RestoreTokenStore>,
) -> Result<PortalSessionInfo, DesktopCaptureError> {
    open_portal_screencast_session_with_bus_address(
        None,
        paint_cursors,
        has_cursor_observer,
        token_store,
    )
}

pub(super) fn open_portal_screencast_session_with_bus_address(
    bus_address: Option<String>,
    paint_cursors: bool,
    has_cursor_observer: bool,
    token_store: Option<&RestoreTokenStore>,
) -> Result<PortalSessionInfo, DesktopCaptureError> {
    let token_store_cloned = token_store.cloned();
    let (open_tx, open_rx) = mpsc::sync_channel::<Result<(u32, OwnedFd), DesktopCaptureError>>(1);
    let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
    let (closed_tx, closed_rx) = mpsc::sync_channel::<()>(1);

    let worker = thread::Builder::new()
        .name("pico-portal-sc".to_owned())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = open_tx.send(Err(DesktopCaptureError::Portal(format!(
                        "failed to create Portal async runtime: {e}"
                    ))));
                    return;
                }
            };
            rt.block_on(async move {
                let builder_res = match bus_address.as_deref() {
                    Some(addr) => zbus::connection::Builder::address(addr),
                    None => zbus::connection::Builder::session(),
                };
                let conn = match builder_res
                    .map_err(|e| DesktopCaptureError::Portal(e.to_string()))
                    .map(|b| b.method_timeout(PORTAL_NON_INTERACTIVE_TIMEOUT))
                {
                    Ok(builder) => match builder.build().await {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = open_tx.send(Err(DesktopCaptureError::Portal(format!(
                                "failed to connect to user session D-Bus: {e}"
                            ))));
                            return;
                        }
                    },
                    Err(err) => {
                        let _ = open_tx.send(Err(err));
                        return;
                    }
                };

                match open_portal_screencast_on_connection(
                    &conn,
                    Some("org.freedesktop.portal.Desktop"),
                    paint_cursors,
                    has_cursor_observer,
                    token_store_cloned.as_ref(),
                )
                .await
                {
                    Ok((session_handle, node_id, pw_fd)) => {
                        if open_tx.send(Ok((node_id, pw_fd))).is_ok() {
                            let _ = close_rx.await;
                        }
                        close_portal_session_on_connection(
                            &conn,
                            Some("org.freedesktop.portal.Desktop"),
                            &session_handle,
                        )
                        .await;
                        let _ = closed_tx.send(());
                    }
                    Err(err) => {
                        let _ = open_tx.send(Err(err));
                    }
                }
            });
        })
        .map_err(|e| DesktopCaptureError::Portal(format!("failed to spawn Portal thread: {e}")))?;

    match open_rx.recv() {
        Ok(Ok((node_id, pw_fd))) => Ok(PortalSessionInfo {
            guard: PortalSessionGuard {
                close_tx: Some(close_tx),
                closed_rx: Some(closed_rx),
                worker: Some(worker),
            },
            node_id,
            pw_fd,
        }),
        Ok(Err(err)) => {
            let _ = worker.join();
            Err(err)
        }
        Err(_) => {
            let _ = worker.join();
            Err(DesktopCaptureError::Portal(
                "Portal thread terminated abnormally".to_owned(),
            ))
        }
    }
}

fn make_portal_token(prefix: &str) -> String {
    let nanos = MonotonicNs::now().as_ns();
    format!("{prefix}_{}_{}", std::process::id(), nanos)
}

/// 按 XDG Desktop Portal `org.freedesktop.portal.Request` 规范，根据连接 `unique_name` 与
/// `handle_token` 推导预订阅对象路径 `/org/freedesktop/portal/desktop/request/<sender>/<token>`。
pub fn portal_request_path_for_sender(unique_name: &str, token: &str) -> String {
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    format!("/org/freedesktop/portal/desktop/request/{sender}/{token}")
}

fn portal_request_path_from_conn(
    conn: &zbus::Connection,
    token: &str,
) -> Result<String, DesktopCaptureError> {
    let unique = conn.unique_name().ok_or_else(|| {
        DesktopCaptureError::Portal("D-Bus connection has no unique name".to_owned())
    })?;
    Ok(portal_request_path_for_sender(unique.as_str(), token))
}

enum PortalResponseSubscription<'a> {
    BusSignal(Box<zbus::proxy::SignalStream<'a>>),
    P2pRule(Box<zbus::MessageStream>),
}

impl PortalResponseSubscription<'_> {
    async fn next_message(&mut self) -> Option<zbus::Message> {
        use zbus::export::futures_core::Stream as _;
        match self {
            Self::BusSignal(stream) => {
                std::future::poll_fn(|cx| std::pin::Pin::new(stream.as_mut()).poll_next(cx)).await
            }
            Self::P2pRule(stream) => loop {
                let next =
                    std::future::poll_fn(|cx| std::pin::Pin::new(stream.as_mut()).poll_next(cx))
                        .await?;
                if let Ok(msg) = next {
                    return Some(msg);
                }
            },
        }
    }
}

async fn subscribe_portal_response<'a>(
    conn: &'a zbus::Connection,
    destination: Option<&'a str>,
    request_path: &str,
) -> Result<PortalResponseSubscription<'a>, DesktopCaptureError> {
    if let Some(dest) = destination {
        let proxy = zbus::Proxy::new(
            conn,
            dest,
            request_path.to_owned(),
            "org.freedesktop.portal.Request",
        )
        .await
        .map_err(|e| DesktopCaptureError::Portal(format!("failed to create Request proxy: {e}")))?;
        let signals = proxy.receive_signal("Response").await.map_err(|e| {
            DesktopCaptureError::Portal(format!("failed to pre-subscribe Request.Response: {e}"))
        })?;
        Ok(PortalResponseSubscription::BusSignal(Box::new(signals)))
    } else {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .path(request_path)
            .map_err(|e| {
                DesktopCaptureError::Portal(format!("failed to build Request path match rule: {e}"))
            })?
            .interface("org.freedesktop.portal.Request")
            .map_err(|e| {
                DesktopCaptureError::Portal(format!(
                    "failed to build Request interface match rule: {e}"
                ))
            })?
            .member("Response")
            .map_err(|e| {
                DesktopCaptureError::Portal(format!(
                    "failed to build Response signal match rule: {e}"
                ))
            })?
            .build();
        let stream = zbus::MessageStream::for_match_rule(rule, conn, Some(4))
            .await
            .map_err(|e| {
                DesktopCaptureError::Portal(format!(
                    "failed to pre-subscribe P2P Request.Response: {e}"
                ))
            })?;
        Ok(PortalResponseSubscription::P2pRule(Box::new(stream)))
    }
}

fn parse_portal_response_message(
    msg: zbus::Message,
) -> Result<HashMap<String, OwnedValue>, DesktopCaptureError> {
    let (response_code, results): (u32, HashMap<String, OwnedValue>) =
        msg.body().deserialize().map_err(|e| {
            DesktopCaptureError::Portal(format!("failed to parse Portal Response: {e}"))
        })?;
    if response_code != 0 {
        return Err(DesktopCaptureError::Portal(format!(
            "Portal ScreenCast request denied or cancelled (response={response_code})"
        )));
    }
    Ok(results)
}

/// 严格按 XDG Desktop Portal 规范执行「先预订阅 `Request::Response` → 再发方法调用 → 限时等待响应」：
/// - 防止服务端在方法返回前立即发出 `Response` 信号导致的漏信号挂死；
/// - 若旧版 Portal 返回的 `OwnedObjectPath` 与预期路径不同，补充订阅实际路径并同时监听；
/// - 强制使用 `tokio::time::timeout` 保护，超时明确返回 `DesktopCaptureError::Portal`。
pub async fn call_portal_request_with_presubscribe<F, Fut>(
    conn: &zbus::Connection,
    destination: Option<&str>,
    expected_request_path: &str,
    response_timeout: Duration,
    invoke_call: F,
) -> Result<HashMap<String, OwnedValue>, DesktopCaptureError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<OwnedObjectPath, DesktopCaptureError>>,
{
    let mut pre_sub = subscribe_portal_response(conn, destination, expected_request_path).await?;
    let actual_handle = invoke_call().await?;

    let msg_opt = if actual_handle.as_str() == expected_request_path {
        tokio::time::timeout(response_timeout, pre_sub.next_message())
            .await
            .map_err(|_| {
                DesktopCaptureError::Portal(format!(
                    "timed out waiting for Portal Request.Response ({response_timeout:?}, path={expected_request_path})"
                ))
            })?
    } else {
        let mut alt_sub =
            subscribe_portal_response(conn, destination, actual_handle.as_str()).await?;
        tokio::time::timeout(response_timeout, async {
            tokio::select! {
                msg = pre_sub.next_message() => msg,
                msg = alt_sub.next_message() => msg,
            }
        })
        .await
        .map_err(|_| {
            DesktopCaptureError::Portal(format!(
                "timed out waiting for Portal Request.Response ({response_timeout:?}, actual={actual_handle})"
            ))
        })?
    };

    let msg = msg_opt.ok_or_else(|| {
        DesktopCaptureError::Portal("Portal Request.Response signal stream closed".to_owned())
    })?;
    parse_portal_response_message(msg)
}

async fn close_portal_session_on_connection(
    conn: &zbus::Connection,
    destination: Option<&str>,
    session_handle: &OwnedObjectPath,
) {
    let close_fut = async {
        let mut builder = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
            .path(session_handle.clone())
            .ok()?
            .interface("org.freedesktop.portal.Session")
            .ok()?;
        if let Some(dest) = destination {
            builder = builder.destination(dest).ok()?;
        }
        let proxy = builder.build().await.ok()?;
        let _: Result<(), _> = proxy.call("Close", &()).await;
        Some(())
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), close_fut).await;
}

pub(super) async fn open_portal_screencast_on_connection(
    conn: &zbus::Connection,
    destination: Option<&str>,
    paint_cursors: bool,
    has_cursor_observer: bool,
    token_store: Option<&RestoreTokenStore>,
) -> Result<(OwnedObjectPath, u32, OwnedFd), DesktopCaptureError> {
    let mut sc_builder = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .path("/org/freedesktop/portal/desktop")
        .map_err(|e| DesktopCaptureError::Portal(format!("invalid ScreenCast path: {e}")))?
        .interface("org.freedesktop.portal.ScreenCast")
        .map_err(|e| DesktopCaptureError::Portal(format!("invalid ScreenCast interface: {e}")))?;
    if let Some(dest) = destination {
        sc_builder = sc_builder
            .destination(dest)
            .map_err(|e| DesktopCaptureError::Portal(format!("invalid ScreenCast dest: {e}")))?;
    }
    let sc = sc_builder.build().await.map_err(|e| {
        DesktopCaptureError::Portal(format!("failed to create ScreenCast proxy: {e}"))
    })?;

    // 1) CreateSession（先预订阅预期 Request 路径，再发起 D-Bus 调用）
    let create_req_tok = make_portal_token("pico_create");
    let session_tok = make_portal_token("pico_sess");
    let create_req_path = if destination.is_some() {
        portal_request_path_from_conn(conn, &create_req_tok)?
    } else {
        portal_request_path_for_sender("p2p", &create_req_tok)
    };
    let create_res = call_portal_request_with_presubscribe(
        conn,
        destination,
        &create_req_path,
        PORTAL_NON_INTERACTIVE_TIMEOUT,
        || async {
            let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
            create_opts.insert("handle_token", Value::from(create_req_tok.as_str()));
            create_opts.insert("session_handle_token", Value::from(session_tok.as_str()));
            sc.call("CreateSession", &(create_opts,))
                .await
                .map_err(|e| DesktopCaptureError::Portal(format!("CreateSession failed: {e}")))
        },
    )
    .await?;
    let session_str: String = create_res
        .get("session_handle")
        .and_then(|v| v.downcast_ref::<String>().ok())
        .ok_or_else(|| {
            DesktopCaptureError::Portal("CreateSession returned no session_handle".to_owned())
        })?;
    let session_handle = OwnedObjectPath::try_from(session_str)
        .map_err(|e| DesktopCaptureError::Portal(format!("invalid session_handle: {e}")))?;

    let post_create: Result<(u32, OwnedFd), DesktopCaptureError> = async {
        let available_cursor_modes = sc
            .get_property::<u32>("AvailableCursorModes")
            .await
            .unwrap_or(2u32);
        let selected_cursor_mode =
            select_portal_cursor_mode(available_cursor_modes, paint_cursors, has_cursor_observer);

        // 2) SelectSources（先预订阅预期 Request 路径，再发起调用；支持 restore_token 与 cursor_mode）
        let sel_req_tok = make_portal_token("pico_sel");
        let sel_req_path = if destination.is_some() {
            portal_request_path_from_conn(conn, &sel_req_tok)?
        } else {
            portal_request_path_for_sender("p2p", &sel_req_tok)
        };
        let restored = token_store.and_then(RestoreTokenStore::load);
        let _ = call_portal_request_with_presubscribe(
            conn,
            destination,
            &sel_req_path,
            PORTAL_NON_INTERACTIVE_TIMEOUT,
            || async {
                let mut sel_opts: HashMap<&str, Value<'_>> = HashMap::new();
                sel_opts.insert("handle_token", Value::from(sel_req_tok.as_str()));
                sel_opts.insert("types", Value::from(1u32)); // 1 = MONITOR
                sel_opts.insert("multiple", Value::from(false));
                sel_opts.insert("cursor_mode", Value::from(selected_cursor_mode));
                sel_opts.insert("persist_mode", Value::from(2u32)); // 2 = Persistent until explicitly revoked
                if let Some(tok) = restored.as_deref() {
                    sel_opts.insert("restore_token", Value::from(tok));
                }
                sc.call("SelectSources", &(&session_handle, sel_opts))
                    .await
                    .map_err(|e| DesktopCaptureError::Portal(format!("SelectSources failed: {e}")))
            },
        )
        .await?;

        // 3) Start（先预订阅预期 Request 路径，允许最长 60s 交互选择超时保护）
        let start_req_tok = make_portal_token("pico_start");
        let start_req_path = if destination.is_some() {
            portal_request_path_from_conn(conn, &start_req_tok)?
        } else {
            portal_request_path_for_sender("p2p", &start_req_tok)
        };
        let start_res = call_portal_request_with_presubscribe(
            conn,
            destination,
            &start_req_path,
            PORTAL_INTERACTIVE_START_TIMEOUT,
            || async {
                let mut start_opts: HashMap<&str, Value<'_>> = HashMap::new();
                start_opts.insert("handle_token", Value::from(start_req_tok.as_str()));
                sc.call("Start", &(&session_handle, "", start_opts))
                    .await
                    .map_err(|e| DesktopCaptureError::Portal(format!("Start failed: {e}")))
            },
        )
        .await?;

        if let (Some(store), Some(new_tok)) = (
            token_store,
            start_res
                .get("restore_token")
                .and_then(|v| v.downcast_ref::<String>().ok()),
        ) {
            let _ = store.save(&new_tok);
        }

        let streams: Vec<(u32, HashMap<String, OwnedValue>)> = start_res
            .get("streams")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(v).ok())
            .ok_or_else(|| {
                DesktopCaptureError::Portal("Start returned no valid streams list".to_owned())
            })?;
        let node_id = streams.first().map(|(id, _)| *id).ok_or_else(|| {
            DesktopCaptureError::Portal("Portal Start returned empty streams".to_owned())
        })?;

        // 4) OpenPipeWireRemote
        let open_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let zfd: zbus::zvariant::OwnedFd = sc
            .call("OpenPipeWireRemote", &(&session_handle, open_opts))
            .await
            .map_err(|e| DesktopCaptureError::Portal(format!("OpenPipeWireRemote failed: {e}")))?;
        let pw_fd: OwnedFd = zfd.into();
        Ok((node_id, pw_fd))
    }
    .await;

    match post_create {
        Ok((node_id, pw_fd)) => Ok((session_handle, node_id, pw_fd)),
        Err(err) => {
            close_portal_session_on_connection(conn, destination, &session_handle).await;
            Err(err)
        }
    }
}
