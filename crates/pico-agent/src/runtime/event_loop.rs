use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use pico_ipc::control::{DiagnosticLogEntry, HostCapabilities};
use pico_ipc::runtime_dir::{RuntimePaths, SingleInstanceLock};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use super::config::RuntimeControlCommand;
use super::control_and_shutdown::{
    graceful_shutdown_core_transport, handle_runtime_control_command,
};
use crate::clipboard::ClipboardError;
use crate::daemon_core::{
    DaemonCore, DesktopCursorStyleUpdate, GuiEventAction, VirtualDisplayAsyncCompleted,
    WirelessConfirmTimeoutEvent,
};
use crate::discovery::{DiscoveryEvent, MdnsServiceHandle};
use crate::gui_ipc::{GuiCommandReply, GuiServerEvent};
use crate::host_input_capture::{HostInputCaptureEvent, LatestHostMotionSlot};
use crate::logging::DiagnosticLogBridgeGuard;
use crate::openxr_ipc::RenderServerEvent;
use crate::protocol_session::{
    DEFAULT_INBOUND_HANDSHAKE_PROBE_TIMEOUT, ProbedInboundTcp, TransportInboundEvent,
    attach_tcp_stream, attach_tcp_stream_with_initial_buf, connect_headset_tcp_with_timeout,
    generate_prc1_token, probe_inbound_tcp_handshake,
};
use crate::tray::TrayAction;
use crate::udp_probe::UdpProbeStatsUpdate;
use crate::wireless_stream::{CompletedOpenXrConsume, WirelessStreamTelemetryUpdate};

pub(super) struct ClipboardReadCompleted {
    pub(super) session_gen: u64,
    pub(super) write_epoch: u64,
    pub(super) result: Result<Vec<pico_protocol::clipboard::RawClipboardCandidate>, ClipboardError>,
    pub(super) reply: Option<oneshot::Sender<Result<bool, String>>>,
}

struct ClipboardWriteCompleted {
    session_gen: u64,
    normalized: pico_protocol::clipboard::NormalizedClipboard,
    result: Result<(), ClipboardError>,
}

struct BackgroundDialCompleted {
    epoch: u64,
    target: SocketAddr,
    result: Result<tokio::net::TcpStream, std::io::Error>,
    manual_reply: Option<oneshot::Sender<GuiCommandReply>>,
}

async fn dial_headset_with_config(
    target: SocketAddr,
    dial_timeout: Duration,
    #[cfg(test)] simulate_unresponsive_dial: bool,
) -> Result<tokio::net::TcpStream, std::io::Error> {
    #[cfg(test)]
    if simulate_unresponsive_dial && target.port() == 1 {
        return tokio::time::timeout(
            dial_timeout,
            std::future::pending::<std::io::Result<tokio::net::TcpStream>>(),
        )
        .await
        .unwrap_or_else(|_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "simulated unresponsive headset TCP connect to {target} timed out after {dial_timeout:?}"
                ),
            ))
        });
    }
    connect_headset_tcp_with_timeout(target, dial_timeout).await
}

pub(super) struct EventLoopContext {
    pub(super) core: DaemonCore,
    pub(super) main_tcp_listener: TcpListener,
    pub(super) discovery_rx: mpsc::Receiver<DiscoveryEvent>,
    pub(super) tray_action_rx: mpsc::Receiver<TrayAction>,
    pub(super) gui_rx: mpsc::Receiver<GuiServerEvent>,
    pub(super) render_rx: mpsc::Receiver<RenderServerEvent>,
    pub(super) transport_tx: mpsc::Sender<TransportInboundEvent>,
    pub(super) transport_rx: mpsc::Receiver<TransportInboundEvent>,
    pub(super) confirm_timeout_rx: mpsc::Receiver<WirelessConfirmTimeoutEvent>,
    pub(super) control_rx: mpsc::Receiver<RuntimeControlCommand>,
    pub(super) udp_probe_stats_rx: mpsc::Receiver<UdpProbeStatsUpdate>,
    pub(super) stream_telemetry_rx: mpsc::Receiver<WirelessStreamTelemetryUpdate>,
    pub(super) vr_complete_rx: mpsc::Receiver<CompletedOpenXrConsume>,
    pub(super) cursor_style_rx: mpsc::Receiver<DesktopCursorStyleUpdate>,
    pub(super) vdisp_op_rx: mpsc::Receiver<VirtualDisplayAsyncCompleted>,
    pub(super) host_capture_crit_rx: mpsc::UnboundedReceiver<HostInputCaptureEvent>,
    pub(super) host_capture_motion_rx: mpsc::Receiver<()>,
    pub(super) host_capture_motion_slot: Arc<LatestHostMotionSlot>,
    pub(super) caps_probe_rx: mpsc::Receiver<(HostCapabilities, Option<String>)>,
    pub(super) caps_probe_pending: bool,
    pub(super) watch_openxr_disk_state: bool,
    pub(super) keepalive_interval: Duration,
    pub(super) dial_timeout: Duration,
    #[cfg(test)]
    pub(super) simulate_unresponsive_dial: bool,
    pub(super) clipboard_poll_interval: Duration,
    pub(super) mdns_handle: Option<MdnsServiceHandle>,
    pub(super) aux_tasks: Vec<JoinHandle<()>>,
    pub(super) render_shutdown_tx: oneshot::Sender<()>,
    pub(super) runtime_paths_for_cleanup: RuntimePaths,
    pub(super) openxr_sockets_for_cleanup: Vec<PathBuf>,
    pub(super) openxr_state_lock_guard: Option<SingleInstanceLock>,
    pub(super) tracing_log_rx: mpsc::Receiver<DiagnosticLogEntry>,
    pub(super) tracing_log_dropped: Arc<AtomicU64>,
    pub(super) tracing_log_guard: DiagnosticLogBridgeGuard,
    pub(super) stopped_tx: watch::Sender<bool>,
}

pub(super) fn spawn_event_loop(ctx: EventLoopContext) -> JoinHandle<()> {
    tokio::spawn(async move {
        let EventLoopContext {
            mut core,
            main_tcp_listener,
            mut discovery_rx,
            mut tray_action_rx,
            mut gui_rx,
            mut render_rx,
            transport_tx,
            mut transport_rx,
            mut confirm_timeout_rx,
            mut control_rx,
            mut udp_probe_stats_rx,
            mut stream_telemetry_rx,
            mut vr_complete_rx,
            mut cursor_style_rx,
            mut vdisp_op_rx,
            mut host_capture_crit_rx,
            mut host_capture_motion_rx,
            host_capture_motion_slot,
            mut caps_probe_rx,
            mut caps_probe_pending,
            watch_openxr_disk_state,
            keepalive_interval,
            dial_timeout,
            #[cfg(test)]
            simulate_unresponsive_dial,
            clipboard_poll_interval,
            mdns_handle,
            aux_tasks,
            render_shutdown_tx,
            runtime_paths_for_cleanup,
            openxr_sockets_for_cleanup,
            openxr_state_lock_guard,
            mut tracing_log_rx,
            tracing_log_dropped,
            tracing_log_guard,
            stopped_tx,
        } = ctx;

        let _tracing_log_guard = tracing_log_guard;
        let (dial_done_tx, mut dial_done_rx) = mpsc::channel::<BackgroundDialCompleted>(16);
        let (clipboard_read_tx, mut clipboard_read_rx) =
            mpsc::channel::<ClipboardReadCompleted>(32);
        let (clipboard_write_tx, mut clipboard_write_rx) =
            mpsc::channel::<ClipboardWriteCompleted>(32);
        let mut shutdown_by_gui_command = false;
        let mut clipboard_poll_ticker = tokio::time::interval(clipboard_poll_interval);
        clipboard_poll_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut clipboard_read_in_flight = false;
        let mut clipboard_write_in_flight = false;
        let mut clipboard_write_epoch: u64 = 0;
        let mut queued_remote_clipboard_write: Option<(
            u64,
            pico_protocol::clipboard::NormalizedClipboard,
        )> = None;
        let mut dial_epoch: u64 = 0;
        let mut active_dial_cancel: Option<oneshot::Sender<()>> = None;
        let (inbound_ready_tx, mut inbound_ready_rx) = mpsc::channel::<ProbedInboundTcp>(16);
        let inbound_probe_sem = Arc::new(tokio::sync::Semaphore::new(8));

        loop {
            let pch_handover_deadline = core
                .next_pch_handover_deadline()
                .map(tokio::time::Instant::from_std);
            let openxr_wait_deadline = core
                .openxr_registry
                .next_wait_deadline()
                .map(tokio::time::Instant::from_std);
            let openxr_session_exit_deadline = core
                .next_openxr_session_exit_deadline()
                .map(tokio::time::Instant::from_std);
            tokio::select! {
                () = async {
                    if let Some(deadline) = pch_handover_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if pch_handover_deadline.is_some() => {
                    core.check_pch_handover_timeout();
                }

                () = async {
                    if let Some(deadline) = openxr_wait_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if openxr_wait_deadline.is_some() => {
                    core.openxr_registry.expire_pending_waits(Instant::now());
                }

                () = async {
                    if let Some(deadline) = openxr_session_exit_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if openxr_session_exit_deadline.is_some() => {
                    core.expire_pending_openxr_session_exit(Instant::now());
                }

                maybe_caps = caps_probe_rx.recv(), if caps_probe_pending => {
                    caps_probe_pending = false;
                    if let Some((probed_caps, gpu_name)) = maybe_caps {
                        core.set_host_capabilities_and_gpu_name(probed_caps, gpu_name);
                    }
                }

                _ = clipboard_poll_ticker.tick() => {
                    if watch_openxr_disk_state {
                        core.poll_openxr_runtime_disk_state();
                    }
                    if !clipboard_read_in_flight
                        && !clipboard_write_in_flight
                        && let Some(session_gen) = core.active_clipboard_poll_session_gen()
                    {
                        clipboard_read_in_flight = true;
                        let backend = core.clipboard_sync.backend_arc();
                        let read_tx = clipboard_read_tx.clone();
                        let write_epoch = clipboard_write_epoch;
                        tokio::task::spawn_blocking(move || {
                            let result = backend.read_candidates();
                            let _ = read_tx.blocking_send(ClipboardReadCompleted {
                                session_gen,
                                write_epoch,
                                result,
                                reply: None,
                            });
                        });
                    }
                }

                Some(read_done) = clipboard_read_rx.recv() => {
                    let is_periodic = read_done.reply.is_none();
                    if is_periodic {
                        clipboard_read_in_flight = false;
                        if read_done.write_epoch != clipboard_write_epoch {
                            continue;
                        }
                    }

                    let active_gen = core.active_authorized_session_gen();
                    let outcome = if active_gen != Some(read_done.session_gen) {
                        Ok(false)
                    } else {
                        match read_done.result {
                            Ok(candidates) => match core
                                .clipboard_sync
                                .on_local_candidates(read_done.session_gen, &candidates)
                            {
                                Ok(crate::clipboard::LocalClipboardOutcome::EmitToPeer(ev)) => {
                                    core.send_ch1_envelope(
                                        &pico_protocol::ch1::Ch1EventEnvelope::Auth(
                                            pico_protocol::ch1::AuthCh1Event::ClipboardUpdate(ev),
                                        ),
                                    );
                                    Ok(true)
                                }
                                Ok(_) => Ok(false),
                                Err(err) => Err(err.to_string()),
                            },
                            Err(err) => {
                                if is_periodic {
                                    tracing::debug!(
                                        target: super::LOG_TARGET,
                                        ?err,
                                        "periodic host clipboard poll failed"
                                    );
                                }
                                Err(err.to_string())
                            }
                        }
                    };

                    if let Some(reply) = read_done.reply {
                        let _ = reply.send(outcome);
                    }
                }

                Some(write_done) = clipboard_write_rx.recv() => {
                    clipboard_write_in_flight = false;
                    if let Err(err) = write_done.result {
                        tracing::debug!(
                            target: super::LOG_TARGET,
                            ?err,
                            "host clipboard write failed; rolling back anti-loopback record"
                        );
                        core.clipboard_sync
                            .rollback_remote_applied(write_done.session_gen, &write_done.normalized);
                    }

                    if let Some((next_gen, next_normalized)) = queued_remote_clipboard_write.take()
                        && core.active_clipboard_poll_session_gen() == Some(next_gen)
                    {
                        clipboard_write_in_flight = true;
                        clipboard_write_epoch = clipboard_write_epoch.wrapping_add(1);
                        let backend = core.clipboard_sync.backend_arc();
                        let write_tx = clipboard_write_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let result = backend.write_normalized(&next_normalized);
                            let _ = write_tx.blocking_send(ClipboardWriteCompleted {
                                session_gen: next_gen,
                                normalized: next_normalized,
                                result,
                            });
                        });
                    }
                }

                Some(entry) = tracing_log_rx.recv() => {
                    let overflow_before =
                        tracing_log_dropped.swap(0, std::sync::atomic::Ordering::AcqRel);
                    if overflow_before > 0 {
                        core.record_dropped_diagnostic_logs(overflow_before);
                    }
                    core.push_diagnostic_log(entry);
                    for _ in 0..63 {
                        match tracing_log_rx.try_recv() {
                            Ok(next_entry) => core.push_diagnostic_log(next_entry),
                            Err(_) => break,
                        }
                    }
                    let overflow_after =
                        tracing_log_dropped.swap(0, std::sync::atomic::Ordering::AcqRel);
                    if overflow_after > 0 {
                        core.record_dropped_diagnostic_logs(overflow_after);
                    }
                }

                Some(exit_res) = core.gui_supervisor.wait_for_exit() => {
                    tracing::debug!(
                        target: super::LOG_TARGET,
                        ?exit_res,
                        "GuiSupervisor reaped pico-gui child exit status"
                    );
                }

                Some(tray_action) = tray_action_rx.recv() => {
                    if core.handle_tray_action(tray_action) {
                        break;
                    }
                }

                Ok((stream, peer_addr)) = main_tcp_listener.accept() => {
                    // 新入站 TCP 连接必须在独立预检任务中完成握手预检（受保护态下需完整通过 Ch0 + Ch1 鉴权），
                    // 才允许移交主状态机，防止端口探测或未鉴权连接打断正在推流的会话或无线确认弹窗。
                    match inbound_probe_sem.clone().try_acquire_owned() {
                        Ok(permit) => {
                            let ready_tx = inbound_ready_tx.clone();
                            let probe_ctx = core.inbound_probe_context();
                            tokio::spawn(async move {
                                let _permit = permit;
                                match probe_inbound_tcp_handshake(
                                    stream,
                                    peer_addr,
                                    probe_ctx,
                                    DEFAULT_INBOUND_HANDSHAKE_PROBE_TIMEOUT,
                                )
                                .await
                                {
                                    Ok(probed) => {
                                        let _ = ready_tx.send(probed).await;
                                    }
                                    Err(reason) => {
                                        tracing::debug!(
                                            target: super::LOG_TARGET,
                                            %peer_addr,
                                            %reason,
                                            "dropped unauthenticated or non-preempting inbound TCP connection without disturbing active session"
                                        );
                                    }
                                }
                            });
                        }
                        Err(_) => {
                            tracing::debug!(
                                target: super::LOG_TARGET,
                                %peer_addr,
                                "inbound TCP handshake probe concurrency limit reached; dropping connection"
                            );
                        }
                    }
                }

                Some(probed) = inbound_ready_rx.recv() => {
                    if !core.should_accept_inbound_preemption(&probed) {
                        tracing::warn!(
                            target: super::LOG_TARGET,
                            peer_addr = %probed.peer_addr,
                            peer_service_id = ?probed.peer_service_id,
                            peer_device_id = ?probed.peer_device_id,
                            ch1_permission_verified = probed.ch1_permission_verified,
                            "rejected inbound TCP preemption while session or wireless confirm is active"
                        );
                        continue;
                    }
                    dial_epoch = dial_epoch.wrapping_add(1);
                    if let Some(cancel_tx) = active_dial_cancel.take() {
                        let _ = cancel_tx.send(());
                    }
                    let conn_id = core.allocate_conn_id();
                    let prc1 = probed.prc1_token.unwrap_or_else(generate_prc1_token);
                    let prefetched_frames = probed.prefetched_frames;
                    let pre_handshaked = probed.pre_handshaked;
                    let handle = attach_tcp_stream_with_initial_buf(
                        conn_id,
                        probed.stream,
                        probed.peer_addr,
                        prc1,
                        false,
                        keepalive_interval,
                        transport_tx.clone(),
                        probed.leftover_buf,
                    );
                    core.attach_new_transport(handle);
                    if let Some(pre) = pre_handshaked {
                        core.restore_pre_handshaked_ch0(conn_id, pre);
                    }
                    for frame in prefetched_frames {
                        core.handle_transport_event(TransportInboundEvent::Frame {
                            conn_id,
                            frame,
                        });
                    }
                }

                Some(disc_ev) = discovery_rx.recv() => {
                    if let Some(dial_target) = core.handle_discovery_event(disc_ev) {
                        dial_epoch = dial_epoch.wrapping_add(1);
                        if let Some(cancel_tx) = active_dial_cancel.take() {
                            let _ = cancel_tx.send(());
                        }
                        let epoch = dial_epoch;
                        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
                        active_dial_cancel = Some(cancel_tx);
                        let done_tx = dial_done_tx.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = cancel_rx => {}
                                res = dial_headset_with_config(
                                    dial_target,
                                    dial_timeout,
                                    #[cfg(test)]
                                    simulate_unresponsive_dial,
                                ) => {
                                    let _ = done_tx
                                        .send(BackgroundDialCompleted {
                                            epoch,
                                            target: dial_target,
                                            result: res,
                                            manual_reply: None,
                                        })
                                        .await;
                                }
                            }
                        });
                    }
                }

                Some(dial_done) = dial_done_rx.recv() => {
                    if dial_done.epoch != dial_epoch {
                        if let Some(reply) = dial_done.manual_reply {
                            let _ = reply.send(GuiCommandReply::from_result(Err(format!(
                                "manual connect to {} was superseded by a newer connection",
                                dial_done.target
                            ))));
                        }
                        continue;
                    }
                    active_dial_cancel = None;
                    match dial_done.result {
                        Ok(stream) => {
                            let conn_id = core.allocate_conn_id();
                            let prc1 = generate_prc1_token();
                            let handle = attach_tcp_stream(
                                conn_id,
                                stream,
                                dial_done.target,
                                prc1,
                                true,
                                keepalive_interval,
                                transport_tx.clone(),
                            );
                            core.attach_new_transport(handle);
                            if let Some(reply) = dial_done.manual_reply {
                                let _ = reply.send(GuiCommandReply::from_result(Ok(())));
                            }
                        }
                        Err(err) => {
                            if let Some(reply) = dial_done.manual_reply {
                                let _ = reply.send(GuiCommandReply::from_result(Err(format!(
                                    "failed to connect to headset {}: {err}",
                                    dial_done.target
                                ))));
                            } else {
                                tracing::warn!(
                                    target: super::LOG_TARGET,
                                    target = %dial_done.target,
                                    ?err,
                                    "reverse TCP connect failed after 19-byte manual probe"
                                );
                            }
                        }
                    }
                }

                Some(tr_ev) = transport_rx.recv() => {
                    core.handle_transport_event(tr_ev);
                    let pending_writes = core.take_pending_remote_clipboard_writes();
                    if let Some((session_gen, normalized)) = pending_writes.into_iter().last() {
                        clipboard_write_epoch = clipboard_write_epoch.wrapping_add(1);
                        if clipboard_write_in_flight {
                            queued_remote_clipboard_write = Some((session_gen, normalized));
                        } else {
                            clipboard_write_in_flight = true;
                            let backend = core.clipboard_sync.backend_arc();
                            let write_tx = clipboard_write_tx.clone();
                            tokio::task::spawn_blocking(move || {
                                let result = backend.write_normalized(&normalized);
                                let _ = write_tx.blocking_send(ClipboardWriteCompleted {
                                    session_gen,
                                    normalized,
                                    result,
                                });
                            });
                        }
                    }
                }

                Some(timeout_ev) = confirm_timeout_rx.recv() => {
                    core.handle_wireless_confirm_timeout(timeout_ev);
                }

                Some(gui_ev) = gui_rx.recv() => {
                    match core.handle_gui_event(gui_ev) {
                        GuiEventAction::None => {}
                        GuiEventAction::ManualDial(pending_dial) => {
                            dial_epoch = dial_epoch.wrapping_add(1);
                            if let Some(cancel_tx) = active_dial_cancel.take() {
                                let _ = cancel_tx.send(());
                            }
                            let epoch = dial_epoch;
                            let target = pending_dial.target;
                            let mut reply_opt = Some(pending_dial.reply);
                            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
                            active_dial_cancel = Some(cancel_tx);
                            let done_tx = dial_done_tx.clone();
                            tokio::spawn(async move {
                                tokio::select! {
                                    _ = cancel_rx => {
                                        if let Some(reply) = reply_opt.take() {
                                            let _ = reply.send(GuiCommandReply::from_result(Err(
                                                format!("manual connect to {target} was cancelled by a newer connection"),
                                            )));
                                        }
                                    }
                                    res = dial_headset_with_config(
                                        target,
                                        dial_timeout,
                                        #[cfg(test)]
                                        simulate_unresponsive_dial,
                                    ) => {
                                        let _ = done_tx
                                            .send(BackgroundDialCompleted {
                                                epoch,
                                                target,
                                                result: res,
                                                manual_reply: reply_opt.take(),
                                            })
                                            .await;
                                    }
                                }
                            });
                        }
                        GuiEventAction::ShutdownAfterReply(flushed_rx) => {
                            let _ =
                                tokio::time::timeout(Duration::from_secs(2), flushed_rx).await;
                            shutdown_by_gui_command = true;
                            break;
                        }
                    }
                }

                Some(render_ev) = render_rx.recv() => {
                    core.handle_render_event(render_ev);
                }

                Some(udp_stats) = udp_probe_stats_rx.recv() => {
                    core.apply_udp_probe_stats(udp_stats);
                }

                Some(cursor_update) = cursor_style_rx.recv() => {
                    core.handle_desktop_cursor_style(cursor_update);
                }

                Some(capture_ev) = host_capture_crit_rx.recv() => {
                    core.handle_host_input_capture_event(capture_ev);
                }

                Some(()) = host_capture_motion_rx.recv() => {
                    while let Ok(crit_ev) = host_capture_crit_rx.try_recv() {
                        core.handle_host_input_capture_event(crit_ev);
                    }
                    if let Some(motion_ev) = host_capture_motion_slot.take_event() {
                        core.handle_host_input_capture_event(HostInputCaptureEvent::InputDevice(
                            motion_ev,
                        ));
                    }
                }

                Some(vdisp_done) = vdisp_op_rx.recv() => {
                    core.handle_virtual_display_async_completed(vdisp_done);
                }

                Some(stream_upd) = stream_telemetry_rx.recv() => {
                    core.apply_wireless_stream_telemetry(stream_upd);
                }

                Some(vr_done) = vr_complete_rx.recv() => {
                    core.complete_vr_openxr_consume(vr_done);
                }

                Some(ctrl) = control_rx.recv() => {
                    if handle_runtime_control_command(
                        &mut core,
                        ctrl,
                        &clipboard_read_tx,
                        clipboard_write_epoch,
                    ) {
                        break;
                    }
                }
            }
        }

        if let Some(cancel_tx) = active_dial_cancel.take() {
            let _ = cancel_tx.send(());
        }
        graceful_shutdown_core_transport(&mut core).await;
        let _ = render_shutdown_tx.send(());
        if let Some(h) = mdns_handle {
            h.shutdown();
        }
        for h in aux_tasks {
            h.abort();
        }
        if shutdown_by_gui_command {
            let _ = core.gui_supervisor.is_running();
        } else {
            core.gui_supervisor.terminate_and_reap().await;
        }
        drop(core);
        let _ = RuntimePaths::remove_stale_socket(&runtime_paths_for_cleanup.gui_socket());
        for sock in &openxr_sockets_for_cleanup {
            let _ = RuntimePaths::remove_stale_socket(sock);
        }
        drop(openxr_state_lock_guard);
        let _ = stopped_tx.send(true);
    })
}
