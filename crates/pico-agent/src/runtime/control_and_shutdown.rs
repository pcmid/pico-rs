use std::os::fd::{AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use super::config::RuntimeControlCommand;
use super::event_loop::ClipboardReadCompleted;
use crate::daemon_core::DaemonCore;
use crate::openxr_ipc::SubmittedOpenXrFrame;

const DEFAULT_SYNC_FD_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn handle_runtime_control_command(
    core: &mut DaemonCore,
    ctrl: RuntimeControlCommand,
    clipboard_read_tx: &mpsc::Sender<ClipboardReadCompleted>,
    clipboard_write_epoch: u64,
) -> bool {
    match ctrl {
        RuntimeControlCommand::PushDiagnosticLog(entry) => {
            core.push_diagnostic_log(entry);
        }
        RuntimeControlCommand::PushDiagnosticLogBurst(entries) => {
            for entry in entries {
                core.push_diagnostic_log(entry);
            }
        }
        RuntimeControlCommand::SetClientLogLevel {
            client_id,
            level,
            reply,
        } => {
            let ok = core.set_client_log_level(client_id, level);
            let _ = reply.send(ok);
        }
        RuntimeControlCommand::TriggerTrayAction(action) => {
            if core.handle_tray_action(action) {
                return true;
            }
        }
        RuntimeControlCommand::QueryTraySnapshot(reply) => {
            let _ = reply.send(core.current_tray_snapshot().clone());
        }
        RuntimeControlCommand::QueryGuiSupervisorStats(reply) => {
            let running = core.gui_supervisor.is_running();
            let _ = reply.send((
                core.gui_supervisor.launch_count(),
                core.gui_supervisor.reaped_count(),
                running,
            ));
        }
        RuntimeControlCommand::QueryGuiChildPid(reply) => {
            let _ = reply.send(core.gui_supervisor.child_pid());
        }
        RuntimeControlCommand::QueryActiveGuiClients(reply) => {
            let _ = reply.send(core.active_gui_client_count());
        }
        RuntimeControlCommand::QuerySecurityStats(reply) => {
            let _ = reply.send(core.security_stats);
        }
        RuntimeControlCommand::QueryAudioBridgeStats(reply) => {
            let _ = reply.send(core.audio_bridge.stats());
        }
        RuntimeControlCommand::QueryHeldOpenXrFds(reply) => {
            let _ = reply.send(core.openxr_registry.total_held_server_fds());
        }
        RuntimeControlCommand::CompleteOpenXrConsume {
            session_id,
            swapchain_id,
            slot_index,
            reply,
        } => {
            let res = core
                .openxr_registry
                .complete_consume(session_id, swapchain_id, slot_index);
            let _ = reply.send(res);
        }
        RuntimeControlCommand::PollLocalClipboard(reply) => {
            if let Some(session_gen) = core.active_authorized_session_gen() {
                let backend = core.clipboard_sync.backend_arc();
                let read_tx = clipboard_read_tx.clone();
                let write_epoch = clipboard_write_epoch;
                tokio::task::spawn_blocking(move || {
                    let result = backend.read_candidates();
                    let _ = read_tx.blocking_send(ClipboardReadCompleted {
                        session_gen,
                        write_epoch,
                        result,
                        reply: Some(reply),
                    });
                });
            } else {
                let _ = reply.send(Ok(false));
            }
        }
        RuntimeControlCommand::TriggerDownlinkAudioCapture { pcm, reply } => {
            core.audio_bridge.inject_test_downlink_pcm(pcm, reply);
        }
        RuntimeControlCommand::EvaluateAbrSample { sample, reply } => {
            let decision = core.evaluate_abr_with_sample(sample);
            let _ = reply.send(decision);
        }
        RuntimeControlCommand::QueryDesktopWorkerBitrates(reply) => {
            let _ = reply.send(core.active_desktop_worker_bitrates_kbps());
        }
        RuntimeControlCommand::EmitAutoRatePanelNow => {
            core.emit_auto_rate_panel_now();
        }
        RuntimeControlCommand::PublishSnapshotNow(reply) => {
            core.publish_state_snapshot();
            let _ = reply.send(core.build_current_state_view().revision);
        }
        RuntimeControlCommand::PublishTrackingTelemetryNow => {
            core.push_tracking_telemetry();
        }
        RuntimeControlCommand::ExitVrStreamingToDesktop(reply) => {
            let res = core.exit_vr_streaming_to_desktop();
            let _ = reply.send(res);
        }
        RuntimeControlCommand::Shutdown => {
            return true;
        }
    }
    false
}

/// 优雅停服收尾顺序：
/// 1) 停止无线推流并入队断开报文、取出底层传输句柄；
/// 2) 等待退休推流工作线程彻底退出并释放其持有的 `outbound_tx` 克隆；
/// 3) 闭合主 `outbound_tx` 并等待写任务自然刷出尾包与半关闭 TCP 写端；
/// 4) 执行其余幂等停服清理并再次兜底等待退休工作线程。
pub(super) async fn graceful_shutdown_core_transport(core: &mut DaemonCore) {
    let transport = core.prepare_shutdown_disconnect();
    core.drain_retiring_workers().await;
    if let Some(transport) = transport {
        transport.flush_and_close(Duration::from_millis(100)).await;
    }
    core.cleanup_for_shutdown();
    core.drain_retiring_workers().await;
}

/// 等待内核 `sync_file`（或测试注入的 `eventfd`/管道）变为可读就绪（`POLLIN`），
/// 确保客户端 GPU 队列完成对 Swapchain 图像的写入后再释放槽位。
fn wait_sync_fd_readable(sync_fd: &OwnedFd, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let rem_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: sync_fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` 指向栈上有效 `pollfd`，`sync_fd` 在调用期间有效。
        let rc = unsafe { libc::poll(&raw mut pfd, 1, rem_ms) };
        if rc > 0 {
            return true;
        }
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        return false;
    }
}

pub(super) fn spawn_default_openxr_frame_drainer(
    mut drain_rx: mpsc::Receiver<SubmittedOpenXrFrame>,
    control_tx: mpsc::Sender<RuntimeControlCommand>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut in_flight = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                maybe_frame = drain_rx.recv() => {
                    let Some(frame) = maybe_frame else {
                        break;
                    };
                    let tx = control_tx.clone();
                    in_flight.spawn(async move {
                        let SubmittedOpenXrFrame {
                            session_id,
                            in_flight_slots,
                            sync_fd,
                            ..
                        } = frame;
                        if let Some(fd) = sync_fd {
                            let ready = tokio::task::spawn_blocking(move || {
                                let ok = wait_sync_fd_readable(&fd, DEFAULT_SYNC_FD_WAIT_TIMEOUT);
                                drop(fd);
                                ok
                            })
                            .await
                            .unwrap_or(false);
                            if !ready {
                                tracing::warn!(
                                    target: super::LOG_TARGET,
                                    session_id,
                                    "default OpenXR frame drainer timed out waiting for sync_fd; releasing slot to avoid deadlock"
                                );
                            }
                        }
                        for (swapchain_id, slot_index) in in_flight_slots {
                            let (reply_tx, reply_rx) = oneshot::channel();
                            if tx
                                .send(RuntimeControlCommand::CompleteOpenXrConsume {
                                    session_id,
                                    swapchain_id,
                                    slot_index,
                                    reply: reply_tx,
                                })
                                .await
                                .is_err()
                            {
                                break;
                            }
                            let _ = reply_rx.await;
                        }
                    });
                }
                Some(_) = in_flight.join_next(), if !in_flight.is_empty() => {}
            }
        }
        in_flight.abort_all();
        while in_flight.join_next().await.is_some() {}
    })
}
