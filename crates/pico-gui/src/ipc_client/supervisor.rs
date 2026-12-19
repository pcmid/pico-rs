use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use bytes::BytesMut;
use pico_ipc::control::{
    ControlClientMessage, ControlCommand, DiagnosticLogLevel, encode_control_frame,
};
use pico_ipc::time::{MonotonicNs, WallUnixMs};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot, watch};

use super::transport::{OutboundFrame, connect_and_handshake, read_loop, write_loop};
use super::{
    ActorInput, ControlClientConfig, ControlClientError, ControlLinkStatus, LinkTelemetrySample,
    LogBatchEvent, StateSnapshotEnvelope, StreamingTelemetrySample, TrackingTelemetrySample,
};

const DEFAULT_WRITE_QUEUE_CAPACITY: usize = 128;

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_supervisor(
    config: ControlClientConfig,
    mut actor_rx: mpsc::Receiver<ActorInput>,
    state_tx: watch::Sender<StateSnapshotEnvelope>,
    link_tx: watch::Sender<ControlLinkStatus>,
    link_telemetry_tx: watch::Sender<Option<LinkTelemetrySample>>,
    tracking_telemetry_tx: watch::Sender<Option<TrackingTelemetrySample>>,
    streaming_telemetry_tx: watch::Sender<Option<StreamingTelemetrySample>>,
    log_tx: mpsc::Sender<LogBatchEvent>,
    client_dropped_logs: Arc<AtomicU64>,
) {
    // 默认订阅 Warn 级别，重连成功后自动通过 ControlHandshake.initial_log_level 同步当前级别。
    let mut desired_log_level = DiagnosticLogLevel::default();
    let mut next_request_id: u64 = 1;
    let mut attempt: u32 = 0;

    loop {
        if attempt == 0 {
            let _ = link_tx.send_replace(ControlLinkStatus::Connecting);
        }

        let hs_result = {
            let hs_fut = connect_and_handshake(&config, desired_log_level);
            tokio::pin!(hs_fut);
            loop {
                tokio::select! {
                    res = &mut hs_fut => break Some(res),
                    maybe_input = actor_rx.recv() => {
                        let Some(input) = maybe_input else {
                            let _ = link_tx.send_replace(ControlLinkStatus::Detached);
                            return;
                        };
                        match input {
                            ActorInput::SendCommand { command, reply } => {
                                if let ControlCommand::SetLogLevel { min_level } = command {
                                    desired_log_level = min_level;
                                }
                                let _ = reply.send(Err(ControlClientError::Offline));
                            }
                            ActorInput::ReconnectNow => {}
                            ActorInput::Detach { done, .. } => {
                                let _ = link_tx.send_replace(ControlLinkStatus::Detached);
                                let _ = done.send(());
                                return;
                            }
                        }
                    }
                }
            }
        };

        let Some(hs_result) = hs_result else {
            return;
        };

        match hs_result {
            Ok(established) => {
                attempt = 0;
                let negotiated_version = established.ack.negotiated_version;
                let initial_tracking = established.ack.initial_state.tracking_telemetry.clone();
                let initial_streaming = established.ack.initial_state.streaming_telemetry.clone();

                let _ = state_tx.send_replace(StateSnapshotEnvelope {
                    state: Arc::new(established.ack.initial_state),
                    observed_at: MonotonicNs::now(),
                });
                let _ = link_telemetry_tx.send_replace(None);
                let _ = tracking_telemetry_tx.send_replace(Some(TrackingTelemetrySample {
                    timestamp: WallUnixMs::now(),
                    telemetry: initial_tracking,
                }));
                let _ = streaming_telemetry_tx.send_replace(Some(StreamingTelemetrySample {
                    timestamp: WallUnixMs::now(),
                    telemetry: initial_streaming,
                }));
                let _ = link_tx.send_replace(ControlLinkStatus::Connected { negotiated_version });

                let detached = run_active_session(
                    established.read_half,
                    established.write_half,
                    established.leftover_buf,
                    &mut desired_log_level,
                    &mut next_request_id,
                    &mut actor_rx,
                    &state_tx,
                    &link_telemetry_tx,
                    &tracking_telemetry_tx,
                    &streaming_telemetry_tx,
                    &log_tx,
                    &client_dropped_logs,
                )
                .await;

                if detached {
                    let _ = link_telemetry_tx.send_replace(None);
                    let _ = tracking_telemetry_tx.send_replace(None);
                    let _ = streaming_telemetry_tx.send_replace(None);
                    let _ = link_tx.send_replace(ControlLinkStatus::Detached);
                    return;
                }
                let _ = link_telemetry_tx.send_replace(None);
                let _ = tracking_telemetry_tx.send_replace(None);
                let _ = streaming_telemetry_tx.send_replace(None);
            }
            Err(err_msg) => {
                attempt = attempt.saturating_add(1);
                let backoff = compute_backoff(config.initial_backoff, config.max_backoff, attempt);
                let _ = link_tx.send_replace(ControlLinkStatus::OfflineReconnecting {
                    attempt,
                    next_retry_ms: backoff.as_millis() as u64,
                    last_error: err_msg,
                });

                let sleep = tokio::time::sleep(backoff);
                tokio::pin!(sleep);

                loop {
                    tokio::select! {
                        () = &mut sleep => break,
                        maybe_input = actor_rx.recv() => {
                            let Some(input) = maybe_input else {
                                let _ = link_tx.send_replace(ControlLinkStatus::Detached);
                                return;
                            };
                            match input {
                                ActorInput::SendCommand { command, reply } => {
                                    if let ControlCommand::SetLogLevel { min_level } = command {
                                        desired_log_level = min_level;
                                    }
                                    let _ = reply.send(Err(ControlClientError::Offline));
                                }
                                ActorInput::ReconnectNow => {
                                    attempt = 0;
                                    break;
                                }
                                ActorInput::Detach { done, .. } => {
                                    let _ = link_tx.send_replace(ControlLinkStatus::Detached);
                                    let _ = done.send(());
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_active_session(
    read_half: OwnedReadHalf,
    write_half: OwnedWriteHalf,
    leftover_buf: BytesMut,
    desired_log_level: &mut DiagnosticLogLevel,
    next_request_id: &mut u64,
    actor_rx: &mut mpsc::Receiver<ActorInput>,
    state_tx: &watch::Sender<StateSnapshotEnvelope>,
    link_telemetry_tx: &watch::Sender<Option<LinkTelemetrySample>>,
    tracking_telemetry_tx: &watch::Sender<Option<TrackingTelemetrySample>>,
    streaming_telemetry_tx: &watch::Sender<Option<StreamingTelemetrySample>>,
    log_tx: &mpsc::Sender<LogBatchEvent>,
    client_dropped_logs: &Arc<AtomicU64>,
) -> bool {
    let (write_tx, write_rx) = mpsc::channel::<OutboundFrame>(DEFAULT_WRITE_QUEUE_CAPACITY);
    let (resp_tx, mut resp_rx) = mpsc::unbounded_channel::<(u64, Result<(), String>)>();
    let (reader_done_tx, mut reader_done_rx) = oneshot::channel::<String>();
    let (writer_done_tx, mut writer_done_rx) = oneshot::channel::<String>();

    let reader_task = tokio::spawn(read_loop(
        read_half,
        leftover_buf,
        state_tx.clone(),
        link_telemetry_tx.clone(),
        tracking_telemetry_tx.clone(),
        streaming_telemetry_tx.clone(),
        log_tx.clone(),
        Arc::clone(client_dropped_logs),
        resp_tx,
        reader_done_tx,
    ));
    let writer_task = tokio::spawn(write_loop(write_half, write_rx, writer_done_tx));

    let mut pending: HashMap<u64, oneshot::Sender<Result<(), ControlClientError>>> = HashMap::new();
    let mut detached = false;

    loop {
        tokio::select! {
            biased;

            Some((request_id, result)) = resp_rx.recv() => {
                if let Some(waiter) = pending.remove(&request_id) {
                    let mapped = match result {
                        Ok(()) => Ok(()),
                        Err(msg) => Err(ControlClientError::ServerRejected(msg)),
                    };
                    let _ = waiter.send(mapped);
                } else {
                    tracing::debug!(
                        target: super::LOG_TARGET,
                        request_id,
                        "ignoring response without a matching pending request"
                    );
                }
            }

            reason = &mut reader_done_rx => {
                tracing::info!(
                    target: super::LOG_TARGET,
                    ?reason,
                    "control connection read half closed; scheduling reconnect"
                );
                break;
            }

            reason = &mut writer_done_rx => {
                tracing::info!(
                    target: super::LOG_TARGET,
                    ?reason,
                    "control connection write half closed; scheduling reconnect"
                );
                break;
            }

            maybe_input = actor_rx.recv() => {
                let Some(input) = maybe_input else {
                    detached = true;
                    break;
                };
                match input {
                    ActorInput::SendCommand { command, reply } => {
                        if let ControlCommand::SetLogLevel { min_level } = command {
                            *desired_log_level = min_level;
                        }
                        let req_id = allocate_request_id(next_request_id);
                        let msg = ControlClientMessage::Request {
                            request_id: req_id,
                            command,
                        };
                        match encode_control_frame(&msg) {
                            Ok(bytes) => {
                                pending.insert(req_id, reply);
                                if write_tx.send(OutboundFrame::Bytes(bytes)).await.is_err() {
                                    if let Some(waiter) = pending.remove(&req_id) {
                                        let _ = waiter.send(Err(ControlClientError::Disconnected));
                                    }
                                    break;
                                }
                            }
                            Err(err) => {
                                let _ = reply.send(Err(ControlClientError::Transport(err.to_string())));
                            }
                        }
                    }
                    ActorInput::ReconnectNow => {}
                    ActorInput::Detach { timeout, done } => {
                        if let Ok(bytes) = encode_control_frame(&ControlClientMessage::Detach) {
                            let (flushed_tx, flushed_rx) = oneshot::channel();
                            let _ = tokio::time::timeout(
                                timeout,
                                write_tx.send(OutboundFrame::Detach {
                                    bytes,
                                    flushed: flushed_tx,
                                }),
                            )
                            .await;
                            let _ = tokio::time::timeout(timeout, flushed_rx).await;
                        }
                        fail_all_pending(&mut pending, || ControlClientError::Detached);
                        reader_task.abort();
                        writer_task.abort();
                        let _ = done.send(());
                        return true;
                    }
                }
            }
        }
    }

    reader_task.abort();
    writer_task.abort();
    if detached {
        fail_all_pending(&mut pending, || ControlClientError::Detached);
    } else {
        fail_all_pending(&mut pending, || ControlClientError::Disconnected);
    }
    detached
}

fn allocate_request_id(counter: &mut u64) -> u64 {
    let id = *counter;
    *counter = counter.saturating_add(1).max(1);
    id
}

fn fail_all_pending(
    pending: &mut HashMap<u64, oneshot::Sender<Result<(), ControlClientError>>>,
    make_err: impl Fn() -> ControlClientError,
) {
    for (_, waiter) in pending.drain() {
        let _ = waiter.send(Err(make_err()));
    }
}

fn compute_backoff(initial: Duration, max: Duration, attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(10);
    let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    initial.saturating_mul(factor).min(max)
}
