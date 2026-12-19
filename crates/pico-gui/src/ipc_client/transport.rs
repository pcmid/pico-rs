use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::{Bytes, BytesMut};
use pico_ipc::control::{
    ControlClientMessage, ControlHandshake, ControlHandshakeAck, ControlServerMessage,
    DiagnosticFrame, DiagnosticLogLevel, encode_control_frame, try_decode_control_frame,
};
use pico_ipc::time::{MonotonicNs, WallUnixMs};
use pico_ipc::version::IPC_PROTOCOL_MAJOR;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot, watch};

use super::{
    ControlClientConfig, LinkTelemetrySample, LogBatchEvent, StateSnapshotEnvelope,
    StreamingTelemetrySample, TrackingTelemetrySample,
};

pub(super) enum OutboundFrame {
    Bytes(Bytes),
    Detach {
        bytes: Bytes,
        flushed: oneshot::Sender<()>,
    },
}

pub(super) struct HandshakeEstablished {
    pub(super) read_half: OwnedReadHalf,
    pub(super) write_half: OwnedWriteHalf,
    pub(super) leftover_buf: BytesMut,
    pub(super) ack: ControlHandshakeAck,
}

pub(super) async fn connect_and_handshake(
    config: &ControlClientConfig,
    initial_log_level: DiagnosticLogLevel,
) -> Result<HandshakeEstablished, String> {
    let connect_fut = async {
        let stream = UnixStream::connect(&config.socket_path)
            .await
            .map_err(|err| {
                format!(
                    "failed to connect to {}: {err}",
                    config.socket_path.display()
                )
            })?;
        let (mut read_half, mut write_half) = stream.into_split();

        let handshake = ControlClientMessage::Handshake(ControlHandshake {
            client_version: config.client_version,
            initial_log_level,
        });
        let hs_bytes = encode_control_frame(&handshake)
            .map_err(|err| format!("failed to encode handshake frame: {err}"))?;
        write_half
            .write_all(&hs_bytes)
            .await
            .map_err(|err| format!("failed to send handshake frame: {err}"))?;
        write_half
            .flush()
            .await
            .map_err(|err| format!("failed to flush handshake frame: {err}"))?;

        let mut buf = BytesMut::with_capacity(4096);
        let ack = loop {
            if let Some(msg) = try_decode_control_frame::<ControlServerMessage>(&mut buf)
                .map_err(|err| format!("failed to decode handshake ack: {err}"))?
            {
                match msg {
                    ControlServerMessage::HandshakeAck(ack) => break *ack,
                    other => {
                        return Err(format!(
                            "unexpected server message during handshake: {other:?}"
                        ));
                    }
                }
            }
            let n = read_half
                .read_buf(&mut buf)
                .await
                .map_err(|err| format!("failed to read handshake ack: {err}"))?;
            if n == 0 {
                return Err("server closed connection before handshake completed".to_owned());
            }
        };

        if ack.negotiated_version.major != IPC_PROTOCOL_MAJOR {
            return Err(format!(
                "incompatible control protocol major version: expected v{IPC_PROTOCOL_MAJOR}.x, got {}",
                ack.negotiated_version
            ));
        }

        Ok(HandshakeEstablished {
            read_half,
            write_half,
            leftover_buf: buf,
            ack,
        })
    };

    tokio::time::timeout(config.handshake_timeout, connect_fut)
        .await
        .map_err(|_| "connection or handshake timed out".to_owned())?
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn read_loop(
    mut reader: OwnedReadHalf,
    mut buf: BytesMut,
    state_tx: watch::Sender<StateSnapshotEnvelope>,
    link_telemetry_tx: watch::Sender<Option<LinkTelemetrySample>>,
    tracking_telemetry_tx: watch::Sender<Option<TrackingTelemetrySample>>,
    streaming_telemetry_tx: watch::Sender<Option<StreamingTelemetrySample>>,
    log_tx: mpsc::Sender<LogBatchEvent>,
    client_dropped_logs: Arc<AtomicU64>,
    resp_tx: mpsc::UnboundedSender<(u64, Result<(), String>)>,
    done_tx: oneshot::Sender<String>,
) {
    let reason = loop {
        match try_decode_control_frame::<ControlServerMessage>(&mut buf) {
            Ok(Some(msg)) => match msg {
                ControlServerMessage::HandshakeAck(ack) => {
                    let tracking = ack.initial_state.tracking_telemetry.clone();
                    let streaming = ack.initial_state.streaming_telemetry.clone();
                    let _ = state_tx.send_replace(StateSnapshotEnvelope {
                        state: Arc::new(ack.initial_state),
                        observed_at: MonotonicNs::now(),
                    });
                    let _ = tracking_telemetry_tx.send_replace(Some(TrackingTelemetrySample {
                        timestamp: WallUnixMs::now(),
                        telemetry: tracking,
                    }));
                    let _ = streaming_telemetry_tx.send_replace(Some(StreamingTelemetrySample {
                        timestamp: WallUnixMs::now(),
                        telemetry: streaming,
                    }));
                }
                ControlServerMessage::StateSnapshot(snapshot) => {
                    let tracking = snapshot.tracking_telemetry.clone();
                    let streaming = snapshot.streaming_telemetry.clone();
                    let _ = state_tx.send_replace(StateSnapshotEnvelope {
                        state: Arc::new(*snapshot),
                        observed_at: MonotonicNs::now(),
                    });
                    let _ = tracking_telemetry_tx.send_replace(Some(TrackingTelemetrySample {
                        timestamp: WallUnixMs::now(),
                        telemetry: tracking,
                    }));
                    let _ = streaming_telemetry_tx.send_replace(Some(StreamingTelemetrySample {
                        timestamp: WallUnixMs::now(),
                        telemetry: streaming,
                    }));
                }
                ControlServerMessage::Response { request_id, result } => {
                    if resp_tx.send((request_id, result)).is_err() {
                        break "response receiver closed".to_owned();
                    }
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::LinkTelemetry {
                    timestamp,
                    rtt_us,
                    rx_kbps,
                }) => {
                    let _ = link_telemetry_tx.send_replace(Some(LinkTelemetrySample {
                        timestamp,
                        rtt_us,
                        rx_kbps,
                    }));
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
                    timestamp,
                    telemetry,
                }) => {
                    let _ = tracking_telemetry_tx.send_replace(Some(TrackingTelemetrySample {
                        timestamp,
                        telemetry,
                    }));
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::StreamingTelemetry {
                    timestamp,
                    telemetry,
                }) => {
                    let _ = streaming_telemetry_tx.send_replace(Some(StreamingTelemetrySample {
                        timestamp,
                        telemetry: *telemetry,
                    }));
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::LogBatch {
                    dropped_logs,
                    entries,
                }) => {
                    let batch = LogBatchEvent {
                        dropped_logs,
                        entries,
                    };
                    if let Err(err) = log_tx.try_send(batch) {
                        match err {
                            mpsc::error::TrySendError::Full(dropped_batch) => {
                                let lost = dropped_batch
                                    .dropped_logs
                                    .saturating_add(dropped_batch.entries.len() as u64);
                                client_dropped_logs.fetch_add(lost, Ordering::Relaxed);
                            }
                            mpsc::error::TrySendError::Closed(_) => {}
                        }
                    }
                }
            },
            Ok(None) => match reader.read_buf(&mut buf).await {
                Ok(0) => break "server closed control connection".to_owned(),
                Ok(_) => {}
                Err(err) => break format!("failed to read control connection: {err}"),
            },
            Err(err) => break format!("failed to decode control frame: {err}"),
        }
    };
    let _ = done_tx.send(reason);
}

pub(super) async fn write_loop(
    mut writer: OwnedWriteHalf,
    mut write_rx: mpsc::Receiver<OutboundFrame>,
    done_tx: oneshot::Sender<String>,
) {
    let reason = loop {
        let Some(frame) = write_rx.recv().await else {
            break "write queue closed".to_owned();
        };
        match frame {
            OutboundFrame::Bytes(bytes) => {
                if let Err(err) = writer.write_all(&bytes).await {
                    break format!("failed to write control frame: {err}");
                }
                if let Err(err) = writer.flush().await {
                    break format!("failed to flush control connection: {err}");
                }
            }
            OutboundFrame::Detach { bytes, flushed } => {
                let _ = writer.write_all(&bytes).await;
                let _ = writer.flush().await;
                let _ = writer.shutdown().await;
                let _ = flushed.send(());
                return;
            }
        }
    };
    let _ = done_tx.send(reason);
}
