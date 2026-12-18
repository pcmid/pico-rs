use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::BytesMut;
use pico_ipc::IpcError;
use pico_ipc::control::{
    ControlClientMessage, ControlCommand, ControlHandshakeAck, ControlServerMessage,
    DaemonStateView, DiagnosticFrame, DiagnosticLogEntry, DiagnosticLogLevel, encode_control_frame,
    try_decode_control_frame,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::version::negotiate_version;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

/// 低优诊断日志环形缓冲区固定槽位数。
pub const DIAGNOSTIC_LOG_RING_CAPACITY: usize = 256;

/// 单次 `DiagnosticFrame::LogBatch` 最大打包条数。
pub const DIAGNOSTIC_LOG_BATCH_MAX: usize = 64;

/// 独立的 256 槽低优日志环形缓冲区 + 累计丢弃计数器。
///
/// 按 `DiagnosticLogLevel::allows` 过滤后入队；满 256 槽时仅覆盖/丢弃最旧低优日志并累加 `dropped_logs`，绝不阻塞。
#[derive(Clone, Debug)]
pub struct DiagnosticLogRing {
    capacity: usize,
    min_level: DiagnosticLogLevel,
    entries: VecDeque<DiagnosticLogEntry>,
    dropped_logs: u64,
    pending_dropped_logs: u64,
}

impl Default for DiagnosticLogRing {
    fn default() -> Self {
        Self::new(DIAGNOSTIC_LOG_RING_CAPACITY, DiagnosticLogLevel::default())
    }
}

impl DiagnosticLogRing {
    pub fn new(capacity: usize, min_level: DiagnosticLogLevel) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            min_level,
            entries: VecDeque::with_capacity(cap),
            dropped_logs: 0,
            pending_dropped_logs: 0,
        }
    }

    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    pub const fn min_level(&self) -> DiagnosticLogLevel {
        self.min_level
    }

    pub fn set_min_level(&mut self, level: DiagnosticLogLevel) {
        self.min_level = level;
        self.entries.retain(|e| level.allows(e.level));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub const fn dropped_logs(&self) -> u64 {
        self.dropped_logs
    }

    /// 尝试压入一条诊断日志：
    /// - 低于当前客户端订阅级别的日志直接过滤跳过（不占槽位也不计入丢弃）；
    /// - 缓冲区满时覆盖最旧槽位并累加 `dropped_logs`。
    pub fn push(&mut self, entry: DiagnosticLogEntry) -> bool {
        if !self.min_level.allows(entry.level) {
            return false;
        }
        if self.entries.len() >= self.capacity {
            let _ = self.entries.pop_front();
            self.dropped_logs = self.dropped_logs.saturating_add(1);
            self.pending_dropped_logs = self.pending_dropped_logs.saturating_add(1);
        }
        self.entries.push_back(entry);
        true
    }

    /// 取出最多 `max_batch` 条待发送日志，附带自上次取出以来新增的丢弃条数并归零待上报增量。
    pub fn drain_batch(&mut self, max_batch: usize) -> Option<(u64, Vec<DiagnosticLogEntry>)> {
        if self.entries.is_empty() {
            return None;
        }
        let count = self.entries.len().min(max_batch.max(1));
        let mut batch = Vec::with_capacity(count);
        for _ in 0..count {
            if let Some(item) = self.entries.pop_front() {
                batch.push(item);
            }
        }
        let delta = std::mem::take(&mut self.pending_dropped_logs);
        Some((delta, batch))
    }
}

/// 单个 GUI 客户端在 `DaemonCore` 内登记的低优诊断下发槽（无内部 `Mutex`，完全非阻塞）。
#[derive(Debug)]
pub struct GuiClientDiagSink {
    pub client_id: u64,
    pub subscribed_level: DiagnosticLogLevel,
    log_tx: mpsc::Sender<DiagnosticLogEntry>,
    dropped_logs: Arc<AtomicU64>,
    level_tx: watch::Sender<DiagnosticLogLevel>,
    telemetry_tx: watch::Sender<Option<DiagnosticFrame>>,
    tracking_tx: watch::Sender<Option<DiagnosticFrame>>,
    streaming_tx: watch::Sender<Option<DiagnosticFrame>>,
}

impl GuiClientDiagSink {
    pub fn set_log_level(&mut self, min_level: DiagnosticLogLevel) {
        self.subscribed_level = min_level;
        let _ = self.level_tx.send_replace(min_level);
    }

    pub fn push_log(&self, entry: &DiagnosticLogEntry) -> bool {
        if !self.subscribed_level.allows(entry.level) {
            return true;
        }
        match self.log_tx.try_send(entry.clone()) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.dropped_logs.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    pub fn push_link_telemetry(&self, frame: DiagnosticFrame) {
        let _ = self.telemetry_tx.send_replace(Some(frame));
    }

    pub fn push_tracking_telemetry(&self, frame: DiagnosticFrame) {
        let _ = self.tracking_tx.send_replace(Some(frame));
    }

    pub fn push_streaming_telemetry(&self, frame: DiagnosticFrame) {
        let _ = self.streaming_tx.send_replace(Some(frame));
    }

    pub fn add_dropped_logs(&self, count: u64) {
        if count > 0 {
            self.dropped_logs.fetch_add(count, Ordering::Relaxed);
        }
    }

    pub fn dropped_logs(&self) -> u64 {
        self.dropped_logs.load(Ordering::Relaxed)
    }
}

/// `DaemonCore` 回复给 `gui.sock` 客户端处理的命令结果及可选的写完刷新通知。
pub struct GuiCommandReply {
    pub result: Result<(), String>,
    /// 当存在该通道时，`gui.sock` 写循环在将该响应帧完整写入并 `flush` 后立即触发，
    /// 保证 `ShutdownAgent` 先回包再退出主循环。
    pub flushed: Option<oneshot::Sender<()>>,
}

impl GuiCommandReply {
    pub fn from_result(result: Result<(), String>) -> Self {
        Self {
            result,
            flushed: None,
        }
    }

    pub fn ok_with_flush(flushed: oneshot::Sender<()>) -> Self {
        Self {
            result: Ok(()),
            flushed: Some(flushed),
        }
    }
}

/// `gui.sock` 服务端发往 `DaemonCore` 的单任务事件。
pub enum GuiServerEvent {
    ClientConnected {
        sink: GuiClientDiagSink,
        reply: oneshot::Sender<DaemonStateView>,
    },
    ClientDisconnected {
        client_id: u64,
    },
    Command {
        client_id: u64,
        request_id: u64,
        command: ControlCommand,
        reply: oneshot::Sender<GuiCommandReply>,
    },
}

/// 直接基于 `pico_ipc::control::encode_control_frame` 写入 `[payload_len: u32 BE][UTF-8 JSON]`。
pub async fn write_control_frame<W, T>(writer: &mut W, msg: &T) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
    T: serde::Serialize,
{
    let frame = encode_control_frame(msg)?;
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// 直接基于 `pico_ipc::control::try_decode_control_frame` 从流式缓冲区读取下一帧控制消息（支持半包与粘包）。
pub async fn read_control_frame_buffered<R, T>(
    reader: &mut R,
    buf: &mut BytesMut,
) -> Result<T, IpcError>
where
    R: AsyncRead + Unpin,
    T: serde::de::DeserializeOwned,
{
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(msg) = try_decode_control_frame(buf)? {
            return Ok(msg);
        }
        let n = reader.read(&mut tmp).await?;
        if n == 0 {
            return Err(IpcError::UnexpectedEof);
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

/// 便捷单帧读取助手（适用于按帧串行交互或测试；若可能有粘包请使用 `read_control_frame_buffered`）。
pub async fn read_control_frame<R, T>(reader: &mut R) -> Result<T, IpcError>
where
    R: AsyncRead + Unpin,
    T: serde::de::DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(IpcError::UnexpectedEof);
        }
        Err(err) => return Err(IpcError::Io(err)),
    }
    let payload_len = u32::from_be_bytes(len_buf) as usize;
    if payload_len > pico_ipc::control::MAX_IPC_FRAME_LEN {
        return Err(IpcError::FrameTooLarge {
            len: payload_len,
            max: pico_ipc::control::MAX_IPC_FRAME_LEN,
        });
    }
    let mut buf = BytesMut::with_capacity(4 + payload_len);
    buf.extend_from_slice(&len_buf);
    buf.resize(4 + payload_len, 0);
    if payload_len > 0 {
        match reader.read_exact(&mut buf[4..]).await {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(IpcError::UnexpectedEof);
            }
            Err(err) => return Err(IpcError::Io(err)),
        }
    }
    try_decode_control_frame(&mut buf)?.ok_or(IpcError::UnexpectedEof)
}

/// 启动 `gui.sock` 控制服务端。
pub async fn spawn_gui_ipc_server(
    socket_path: &Path,
    state_rx: watch::Receiver<Arc<DaemonStateView>>,
    core_tx: mpsc::Sender<GuiServerEvent>,
) -> Result<JoinHandle<()>, IpcError> {
    RuntimePaths::remove_stale_socket(socket_path)?;
    let listener = UnixListener::bind(socket_path)?;
    let _ = std::fs::set_permissions(
        socket_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    );

    let next_client_id = Arc::new(AtomicU64::new(1));
    let handle = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let client_id = next_client_id.fetch_add(1, Ordering::Relaxed);
                    let client_state_rx = state_rx.clone();
                    let client_core_tx = core_tx.clone();
                    tokio::spawn(async move {
                        handle_gui_client(client_id, stream, client_state_rx, client_core_tx).await;
                    });
                }
                Err(err) => {
                    tracing::warn!(?err, "gui.sock accept failed");
                    break;
                }
            }
        }
    });

    Ok(handle)
}

async fn handle_gui_client(
    client_id: u64,
    stream: UnixStream,
    mut state_rx: watch::Receiver<Arc<DaemonStateView>>,
    core_tx: mpsc::Sender<GuiServerEvent>,
) {
    let (mut reader, mut writer) = stream.into_split();
    let mut read_buf = BytesMut::with_capacity(8 * 1024);

    // 1. 必须先完成 Control v2.0 握手，并读取客户端订阅的初始日志级别（默认 Warn）
    let first_msg: ControlClientMessage =
        match read_control_frame_buffered(&mut reader, &mut read_buf).await {
            Ok(msg) => msg,
            Err(err) => {
                tracing::debug!(client_id, ?err, "GUI client disconnected before handshake");
                return;
            }
        };
    let handshake = match first_msg {
        ControlClientMessage::Handshake(hs) => hs,
        other => {
            tracing::warn!(
                client_id,
                ?other,
                "GUI client first frame is not Handshake; rejecting connection"
            );
            return;
        }
    };
    let negotiated_version = match negotiate_version(handshake.client_version) {
        Ok(ver) => ver,
        Err(err) => {
            tracing::warn!(
                client_id,
                ?err,
                "GUI client IPC major version mismatch; closing connection"
            );
            return;
        }
    };
    let initial_log_level = handshake.initial_log_level;

    // 2. 向 DaemonCore 登记客户端（独立 256 槽低优日志缓冲 + 动态日志级别 + 获取实时 DaemonStateView）
    let (log_tx, mut log_rx) = mpsc::channel::<DiagnosticLogEntry>(DIAGNOSTIC_LOG_RING_CAPACITY);
    let dropped_logs = Arc::new(AtomicU64::new(0));
    let (level_tx, mut level_rx) = watch::channel(initial_log_level);
    let (telemetry_tx, mut telemetry_rx) = watch::channel::<Option<DiagnosticFrame>>(None);
    let (tracking_tx, mut tracking_rx) = watch::channel::<Option<DiagnosticFrame>>(None);
    let (streaming_tx, mut streaming_rx) = watch::channel::<Option<DiagnosticFrame>>(None);
    let sink = GuiClientDiagSink {
        client_id,
        subscribed_level: initial_log_level,
        log_tx,
        dropped_logs: Arc::clone(&dropped_logs),
        level_tx,
        telemetry_tx,
        tracking_tx,
        streaming_tx,
    };

    let (init_tx, init_rx) = oneshot::channel();
    if core_tx
        .send(GuiServerEvent::ClientConnected {
            sink,
            reply: init_tx,
        })
        .await
        .is_err()
    {
        return;
    }
    let Ok(initial_state) = init_rx.await else {
        return;
    };
    let mut last_sent_revision = initial_state.revision;
    let _ = state_rx.borrow_and_update();

    let ack = ControlServerMessage::HandshakeAck(Box::new(ControlHandshakeAck {
        negotiated_version,
        initial_state,
    }));
    if write_control_frame(&mut writer, &ack).await.is_err() {
        let _ = core_tx
            .send(GuiServerEvent::ClientDisconnected { client_id })
            .await;
        return;
    }

    // 3. 启动高优响应通道（控制命令应答绝不被日志阻塞）
    let (resp_tx, mut resp_rx) =
        mpsc::channel::<(ControlServerMessage, Option<oneshot::Sender<()>>)>(128);
    let reader_core_tx = core_tx.clone();
    let reader_task = tokio::spawn(async move {
        loop {
            match read_control_frame_buffered::<_, ControlClientMessage>(&mut reader, &mut read_buf)
                .await
            {
                Ok(ControlClientMessage::Request {
                    request_id,
                    command,
                }) => {
                    let (reply_tx, reply_rx) = oneshot::channel();
                    if reader_core_tx
                        .send(GuiServerEvent::Command {
                            client_id,
                            request_id,
                            command,
                            reply: reply_tx,
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                    let reply = reply_rx.await.unwrap_or_else(|_| {
                        GuiCommandReply::from_result(Err("agent core has shut down".to_owned()))
                    });
                    if resp_tx
                        .send((
                            ControlServerMessage::Response {
                                request_id,
                                result: reply.result,
                            },
                            reply.flushed,
                        ))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(ControlClientMessage::Detach) => {
                    tracing::debug!(
                        client_id,
                        "GUI client sent Detach; closing connection gracefully"
                    );
                    break;
                }
                Ok(ControlClientMessage::Handshake(_)) => {
                    tracing::warn!(client_id, "GUI client sent duplicate Handshake; ignoring");
                }
                Err(_) => break,
            }
        }
    });

    // 4. 严格分优写循环：
    //    优先级 1：控制命令应答 Response（零丢失）
    //    优先级 2：最新 DaemonStateView 快照（watch 通道保证最新快照零丢失）
    //    优先级 3：实时更新订阅日志阈值、低优日志批次（256 槽环形缓冲 + dropped_logs）与链路/追踪遥测
    let mut ring = DiagnosticLogRing::new(DIAGNOSTIC_LOG_RING_CAPACITY, initial_log_level);
    loop {
        tokio::select! {
            biased;

            maybe_resp = resp_rx.recv() => {
                match maybe_resp {
                    Some((msg, flushed_tx)) => {
                        if flushed_tx.is_none() && state_rx.has_changed().unwrap_or(false) {
                            let snap = state_rx.borrow_and_update().clone();
                            if snap.revision > last_sent_revision {
                                last_sent_revision = snap.revision;
                                let snap_msg =
                                    ControlServerMessage::StateSnapshot(Box::new((*snap).clone()));
                                if write_control_frame(&mut writer, &snap_msg).await.is_err() {
                                    break;
                                }
                            }
                        }
                        let write_ok = write_control_frame(&mut writer, &msg).await.is_ok();
                        if let Some(tx) = flushed_tx {
                            let _ = tx.send(());
                        }
                        if !write_ok {
                            break;
                        }
                    }
                    None => break,
                }
            }

            changed = state_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let snap = state_rx.borrow_and_update().clone();
                if snap.revision > last_sent_revision {
                    last_sent_revision = snap.revision;
                    let msg = ControlServerMessage::StateSnapshot(Box::new((*snap).clone()));
                    if write_control_frame(&mut writer, &msg).await.is_err() {
                        break;
                    }
                }
            }

            level_changed = level_rx.changed() => {
                if level_changed.is_err() {
                    break;
                }
                let new_level = *level_rx.borrow_and_update();
                ring.set_min_level(new_level);
            }

            maybe_log = log_rx.recv() => {
                let Some(first_entry) = maybe_log else {
                    break;
                };
                ring.push(first_entry);
                while ring.len() < DIAGNOSTIC_LOG_BATCH_MAX {
                    match log_rx.try_recv() {
                        Ok(next_entry) => {
                            ring.push(next_entry);
                        }
                        Err(_) => break,
                    }
                }
                if let Some((ring_dropped_delta, mut entries)) =
                    ring.drain_batch(DIAGNOSTIC_LOG_BATCH_MAX)
                {
                    let channel_dropped_delta = dropped_logs.swap(0, Ordering::AcqRel);
                    let batch_dropped = channel_dropped_delta.saturating_add(ring_dropped_delta);
                    let frame = if entries.len() == 1 {
                        DiagnosticFrame::single_log(batch_dropped, entries.pop().unwrap())
                    } else {
                        DiagnosticFrame::LogBatch {
                            dropped_logs: batch_dropped,
                            entries,
                        }
                    };
                    if write_control_frame(&mut writer, &ControlServerMessage::Diagnostic(frame)).await.is_err() {
                        break;
                    }
                }
            }

            tel_changed = telemetry_rx.changed() => {
                if tel_changed.is_err() {
                    break;
                }
                let maybe_frame = telemetry_rx.borrow_and_update().clone();
                if let Some(frame) = maybe_frame
                    && write_control_frame(&mut writer, &ControlServerMessage::Diagnostic(frame)).await.is_err()
                {
                    break;
                }
            }

            trk_changed = tracking_rx.changed() => {
                if trk_changed.is_err() {
                    break;
                }
                let maybe_frame = tracking_rx.borrow_and_update().clone();
                if let Some(frame) = maybe_frame
                    && write_control_frame(&mut writer, &ControlServerMessage::Diagnostic(frame)).await.is_err()
                {
                    break;
                }
            }

            st_changed = streaming_rx.changed() => {
                if st_changed.is_err() {
                    break;
                }
                let maybe_frame = streaming_rx.borrow_and_update().clone();
                if let Some(frame) = maybe_frame
                    && write_control_frame(&mut writer, &ControlServerMessage::Diagnostic(frame)).await.is_err()
                {
                    break;
                }
            }
        }
    }

    reader_task.abort();
    let _ = core_tx
        .send(GuiServerEvent::ClientDisconnected { client_id })
        .await;
}
