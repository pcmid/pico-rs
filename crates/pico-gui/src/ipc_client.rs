use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use pico_ipc::control::{
    ControlClientMessage, ControlCommand, ControlHandshake, ControlHandshakeAck,
    ControlServerMessage, DaemonStateView, DiagnosticFrame, DiagnosticLogEntry, DiagnosticLogLevel,
    StreamingTelemetryView, TrackingTelemetryView, UiLanguagePreference, encode_control_frame,
    try_decode_control_frame,
};
use pico_ipc::time::{MonotonicNs, WallUnixMs};
use pico_ipc::version::{IPC_PROTOCOL_MAJOR, IpcVersion};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot, watch};

const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_DETACH_TIMEOUT: Duration = Duration::from_millis(250);
const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(300);
const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(5);
const DEFAULT_LOG_CHANNEL_CAPACITY: usize = 256;
const DEFAULT_WRITE_QUEUE_CAPACITY: usize = 128;

#[derive(Clone, Debug)]
pub struct ControlClientConfig {
    pub socket_path: PathBuf,
    pub client_version: IpcVersion,
    pub handshake_timeout: Duration,
    pub detach_timeout: Duration,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub log_channel_capacity: usize,
}

impl ControlClientConfig {
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            client_version: IpcVersion::CURRENT,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            detach_timeout: DEFAULT_DETACH_TIMEOUT,
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
            log_channel_capacity: DEFAULT_LOG_CHANNEL_CAPACITY,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ControlClientError {
    #[error("background daemon is currently offline; wait for automatic reconnection")]
    Offline,

    #[error("control connection closed before the request completed")]
    Disconnected,

    #[error("control panel is exiting; request cancelled")]
    Detached,

    #[error("daemon rejected request: {0}")]
    ServerRejected(String),

    #[error("encoding or transport error: {0}")]
    Transport(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlLinkStatus {
    Connecting,
    Connected {
        negotiated_version: IpcVersion,
    },
    OfflineReconnecting {
        attempt: u32,
        next_retry_ms: u64,
        last_error: String,
    },
    Detached,
}

impl ControlLinkStatus {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }
}

/// 绑定单调接收时间戳的最新 `DaemonStateView` 快照，供 30 秒倒计时等时间计算使用。
#[derive(Clone, Debug)]
pub struct StateSnapshotEnvelope {
    pub state: Arc<DaemonStateView>,
    pub observed_at: MonotonicNs,
}

impl Default for StateSnapshotEnvelope {
    fn default() -> Self {
        Self {
            state: Arc::new(DaemonStateView::default()),
            observed_at: MonotonicNs::now(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkTelemetrySample {
    pub timestamp: WallUnixMs,
    pub rtt_us: u64,
    pub rx_kbps: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrackingTelemetrySample {
    pub timestamp: WallUnixMs,
    pub telemetry: TrackingTelemetryView,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StreamingTelemetrySample {
    pub timestamp: WallUnixMs,
    pub telemetry: StreamingTelemetryView,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogBatchEvent {
    pub dropped_logs: u64,
    pub entries: Vec<DiagnosticLogEntry>,
}

enum ActorInput {
    SendCommand {
        command: ControlCommand,
        reply: oneshot::Sender<Result<(), ControlClientError>>,
    },
    ReconnectNow,
    Detach {
        timeout: Duration,
        done: oneshot::Sender<()>,
    },
}

enum OutboundFrame {
    Bytes(Bytes),
    Detach {
        bytes: Bytes,
        flushed: oneshot::Sender<()>,
    },
}

/// 单连接读写分离异步 `ControlIpcClient` 的外部句柄。
#[derive(Clone)]
pub struct ControlIpcHandle {
    actor_tx: mpsc::Sender<ActorInput>,
    state_rx: watch::Receiver<StateSnapshotEnvelope>,
    link_rx: watch::Receiver<ControlLinkStatus>,
    link_telemetry_rx: watch::Receiver<Option<LinkTelemetrySample>>,
    tracking_telemetry_rx: watch::Receiver<Option<TrackingTelemetrySample>>,
    streaming_telemetry_rx: watch::Receiver<Option<StreamingTelemetrySample>>,
    client_dropped_logs: Arc<AtomicU64>,
    default_detach_timeout: Duration,
}

impl ControlIpcHandle {
    pub fn state_receiver(&self) -> watch::Receiver<StateSnapshotEnvelope> {
        self.state_rx.clone()
    }

    pub fn link_receiver(&self) -> watch::Receiver<ControlLinkStatus> {
        self.link_rx.clone()
    }

    pub fn link_telemetry_receiver(&self) -> watch::Receiver<Option<LinkTelemetrySample>> {
        self.link_telemetry_rx.clone()
    }

    pub fn tracking_telemetry_receiver(&self) -> watch::Receiver<Option<TrackingTelemetrySample>> {
        self.tracking_telemetry_rx.clone()
    }

    pub fn streaming_telemetry_receiver(
        &self,
    ) -> watch::Receiver<Option<StreamingTelemetrySample>> {
        self.streaming_telemetry_rx.clone()
    }

    pub fn latest_state(&self) -> StateSnapshotEnvelope {
        self.state_rx.borrow().clone()
    }

    pub fn link_status(&self) -> ControlLinkStatus {
        self.link_rx.borrow().clone()
    }

    pub fn latest_link_telemetry(&self) -> Option<LinkTelemetrySample> {
        *self.link_telemetry_rx.borrow()
    }

    pub fn latest_tracking_telemetry(&self) -> Option<TrackingTelemetrySample> {
        self.tracking_telemetry_rx.borrow().clone()
    }

    pub fn latest_streaming_telemetry(&self) -> Option<StreamingTelemetrySample> {
        self.streaming_telemetry_rx.borrow().clone()
    }

    /// 取出并清零客户端低优先级日志缓冲队列满时本地丢弃的日志条数。
    pub fn take_client_dropped_logs(&self) -> u64 {
        self.client_dropped_logs.swap(0, Ordering::AcqRel)
    }

    /// 在调用线程（如 GPUI 主线程）按调用先后顺序同步入队控制命令，返回异步等待结果的 `oneshot::Receiver`，
    /// 避免多线程 `tokio::spawn` 竞争入队造成全量配置覆盖乱序。
    pub fn enqueue_command(
        &self,
        command: ControlCommand,
    ) -> oneshot::Receiver<Result<(), ControlClientError>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        match self.actor_tx.try_send(ActorInput::SendCommand {
            command,
            reply: reply_tx,
        }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Closed(ActorInput::SendCommand { reply, .. })) => {
                let _ = reply.send(Err(ControlClientError::Detached));
            }
            Err(mpsc::error::TrySendError::Full(ActorInput::SendCommand { reply, .. })) => {
                let _ = reply.send(Err(ControlClientError::Transport(
                    "control command queue is full".to_owned(),
                )));
            }
            Err(_) => unreachable!(),
        }
        reply_rx
    }

    pub async fn send_command(&self, command: ControlCommand) -> Result<(), ControlClientError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.actor_tx
            .send(ActorInput::SendCommand {
                command,
                reply: reply_tx,
            })
            .await
            .map_err(|_| ControlClientError::Detached)?;
        reply_rx
            .await
            .map_err(|_| ControlClientError::Disconnected)?
    }

    pub async fn set_log_level(
        &self,
        min_level: DiagnosticLogLevel,
    ) -> Result<(), ControlClientError> {
        self.send_command(ControlCommand::SetLogLevel { min_level })
            .await
    }

    pub async fn connect_manual_peer(
        &self,
        peer_ip: String,
        peer_port: Option<u16>,
    ) -> Result<(), ControlClientError> {
        self.send_command(ControlCommand::ConnectManualPeer { peer_ip, peer_port })
            .await
    }

    pub async fn set_system_openxr_runtime(
        &self,
        activate_pico: bool,
    ) -> Result<(), ControlClientError> {
        self.send_command(ControlCommand::SetSystemOpenXrRuntime { activate_pico })
            .await
    }

    pub async fn set_ui_language(
        &self,
        pref: UiLanguagePreference,
    ) -> Result<(), ControlClientError> {
        self.send_command(ControlCommand::SetUiLanguage(pref)).await
    }

    /// 请求后台 `pico-agent` 优雅清理并退出（退出码 `0`）。
    pub async fn shutdown_agent(&self) -> Result<(), ControlClientError> {
        self.send_command(ControlCommand::ShutdownAgent).await
    }

    /// 立即唤醒离线退避重连循环并重置退避计数（用于拉起后台后快速建连）。
    pub fn trigger_reconnect_now(&self) {
        let _ = self.actor_tx.try_send(ActorInput::ReconnectNow);
    }

    /// 关闭窗口前发送 `Detach` 并等待短超时，绝不因后台无响应卡死关窗。
    pub async fn detach(&self, timeout: Option<Duration>) {
        let timeout = timeout.unwrap_or(self.default_detach_timeout);
        let (done_tx, done_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorInput::Detach {
                timeout,
                done: done_tx,
            })
            .await
            .is_err()
        {
            return;
        }
        let _ = tokio::time::timeout(timeout + Duration::from_millis(100), done_rx).await;
    }
}

/// 在非 Tokio 线程（如 GPUI 主线程）上带超时阻塞请求 `ShutdownAgent`。
///
/// 关键约束：`tokio::time::timeout(...)` 必须在 `tokio_rt.block_on(async move { ... })` 内部
/// 延迟创建与求值，绝不可在进入 `block_on` 之前求值，否则在无 Tokio reactor 的线程上会直接 panic。
pub fn blocking_shutdown_agent_with_timeout(
    tokio_rt: &tokio::runtime::Runtime,
    ipc: &ControlIpcHandle,
    timeout: Duration,
) -> Result<(), ControlClientError> {
    let ipc = ipc.clone();
    tokio_rt.block_on(async move {
        match tokio::time::timeout(timeout, ipc.shutdown_agent()).await {
            Ok(res) => res,
            Err(_) => Err(ControlClientError::Transport(
                "shutdown_agent request timed out".to_owned(),
            )),
        }
    })
}

/// 启动 `ControlIpcClient` 后台异步连接与退避重连监督任务。
pub struct ControlIpcClient;

impl ControlIpcClient {
    pub fn spawn(config: ControlClientConfig) -> (ControlIpcHandle, mpsc::Receiver<LogBatchEvent>) {
        let (actor_tx, actor_rx) = mpsc::channel(128);
        let (state_tx, state_rx) = watch::channel(StateSnapshotEnvelope::default());
        let (link_tx, link_rx) = watch::channel(ControlLinkStatus::Connecting);
        let (link_telemetry_tx, link_telemetry_rx) = watch::channel(None);
        let (tracking_telemetry_tx, tracking_telemetry_rx) = watch::channel(None);
        let (streaming_telemetry_tx, streaming_telemetry_rx) = watch::channel(None);
        let (log_tx, log_rx) = mpsc::channel(config.log_channel_capacity.max(1));
        let client_dropped_logs = Arc::new(AtomicU64::new(0));
        let default_detach_timeout = config.detach_timeout;

        let handle = ControlIpcHandle {
            actor_tx,
            state_rx,
            link_rx,
            link_telemetry_rx,
            tracking_telemetry_rx,
            streaming_telemetry_rx,
            client_dropped_logs: Arc::clone(&client_dropped_logs),
            default_detach_timeout,
        };

        tokio::spawn(run_supervisor(
            config,
            actor_rx,
            state_tx,
            link_tx,
            link_telemetry_tx,
            tracking_telemetry_tx,
            streaming_telemetry_tx,
            log_tx,
            client_dropped_logs,
        ));

        (handle, log_rx)
    }
}

struct HandshakeEstablished {
    read_half: OwnedReadHalf,
    write_half: OwnedWriteHalf,
    leftover_buf: BytesMut,
    ack: ControlHandshakeAck,
}

async fn connect_and_handshake(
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
async fn run_supervisor(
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
                    tracing::debug!(request_id, "ignoring response without a matching pending request");
                }
            }

            reason = &mut reader_done_rx => {
                tracing::info!(?reason, "control connection read half closed; scheduling reconnect");
                break;
            }

            reason = &mut writer_done_rx => {
                tracing::info!(?reason, "control connection write half closed; scheduling reconnect");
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

#[allow(clippy::too_many_arguments)]
async fn read_loop(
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

async fn write_loop(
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
