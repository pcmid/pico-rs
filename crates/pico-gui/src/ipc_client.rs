mod supervisor;
mod transport;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use pico_ipc::control::{
    ControlCommand, DaemonStateView, DiagnosticLogEntry, DiagnosticLogLevel,
    StreamingTelemetryView, TrackingTelemetryView, UiLanguagePreference,
};
use pico_ipc::time::{MonotonicNs, WallUnixMs};
use pico_ipc::version::IpcVersion;
use tokio::sync::{mpsc, oneshot, watch};

use self::supervisor::run_supervisor;

const LOG_TARGET: &str = module_path!();

const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_DETACH_TIMEOUT: Duration = Duration::from_millis(250);
const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(300);
const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(5);
const DEFAULT_LOG_CHANNEL_CAPACITY: usize = 256;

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
