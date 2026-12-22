#[cfg(test)]
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use pico_ipc::time::MonotonicNs;
use pico_protocol::ch0::{build_clock_sync_request, build_clock_sync_response};
use pico_protocol::frame::MuxFrame;
use pico_protocol::messages::{ClockSyncRequest, ClockSyncResponse};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinHandle};

use crate::connection_slot::ConnId;

// =============================================================================
// 底层 TCP 多路复用传输句柄（随 `ConnId` 生命周期 RAII 清理读写任务与保活定时器）
// =============================================================================

#[derive(Debug)]
pub enum TransportInboundEvent {
    Frame {
        conn_id: ConnId,
        frame: MuxFrame,
    },
    Closed {
        conn_id: ConnId,
        reason: String,
    },
    KeepAliveTick {
        conn_id: ConnId,
    },
    /// TCP 写任务在将 `ClockSyncRequest` 写入套接字前瞬间采样的真实发送时间戳。
    ClockSyncSent {
        conn_id: ConnId,
        seq: u32,
        sent_at: Instant,
        t1_mono_us: u64,
    },
}

/// 高优控制出站消息（优先于媒体队列刷出，绝不被视频/音频大包挤占或阻塞）。
#[derive(Clone, Debug)]
pub enum ControlOutboundItem {
    /// 已编码完成的控制 `MuxFrame`（`PRC1` 前导帧、Ch0 保活/握手、Ch1 控制事件、`autoRatePanel`）。
    Raw(Bytes),
    /// 出站 Ch0 `ClockSyncRequest(3002)`：在 `writer.write_all` 前即时采样 `t1` 并编码。
    ClockSyncRequest { seq: u32 },
    /// 出站 Ch0 `ClockSyncResponse(3002)`：入站解码时已采 `server_recv_us (t2)`，在 `writer.write_all` 前即时采样 `server_send_us (t3)`。
    ClockSyncResponse {
        ch0_seq: u32,
        sync_seq: u32,
        client_send_us: u64,
        server_recv_us: u64,
    },
}

/// `ClockSyncRequest` 在 `writer.write_all` 前现场采样的 `(seq, sent_at, t1_mono_us)` 元组。
pub type ClockSyncSentStamp = (u32, Instant, u64);

impl ControlOutboundItem {
    /// 在真正写入 TCP 套接字前现场采样时间戳并编码为线缆 `MuxFrame` 字节（同时返回可选的 `ClockSyncRequest` 写前时刻供回传跟踪器）。
    pub fn encode_just_before_write(&self) -> Option<(Bytes, Option<ClockSyncSentStamp>)> {
        match self {
            Self::Raw(bytes) => Some((bytes.clone(), None)),
            Self::ClockSyncRequest { seq } => {
                let sent_at = Instant::now();
                let t1_mono_us = MonotonicNs::now_non_negative_us();
                let req = ClockSyncRequest {
                    seq: *seq,
                    client_send_us: t1_mono_us,
                };
                let mux = build_clock_sync_request(*seq, &req)
                    .encode_mux_frame()
                    .ok()?;
                Some((mux, Some((*seq, sent_at, t1_mono_us))))
            }
            Self::ClockSyncResponse {
                ch0_seq,
                sync_seq,
                client_send_us,
                server_recv_us,
            } => {
                let t3_send_us = MonotonicNs::now_non_negative_us().max(*server_recv_us);
                let resp = ClockSyncResponse {
                    seq: *sync_seq,
                    client_send_us: *client_send_us,
                    server_recv_us: *server_recv_us,
                    server_send_us: t3_send_us,
                };
                let mux = build_clock_sync_response(*ch0_seq, &resp)
                    .encode_mux_frame()
                    .ok()?;
                Some((mux, None))
            }
        }
    }
}

/// 可背压媒体出站消息：支持下行音频、桌面单轨视频与 VR 双目原子成对视频提交。
/// 每项均绑定入队时的出站媒体世代 `media_epoch`，`writer_task` 消费前强制校验与当前世代一致，
/// 确保拆轨、切流或断开回 `Ch1Idle` 后已排队在 `media_rx` 的旧媒体帧与旧排空控制帧绝不倒灌写上 TCP。
#[derive(Clone, Debug)]
pub enum MediaOutboundItem {
    /// 非视频单帧媒体 `MuxFrame`（下行 10 ms 裸 PCM 音频帧等，不受视频 `awaiting_idr` 丢帧影响）。
    Single { media_epoch: u64, frame: Bytes },
    /// 单路视频帧（桌面 HEVC）：携带出站通道与关键帧标记，供写任务在 `awaiting_idr` 期间直接丢弃队列中已积压的旧 P 帧。
    VideoSingle {
        media_epoch: u64,
        channel: u8,
        is_keyframe: bool,
        frame: Bytes,
    },
    /// VR 双目同 `frame_index` 原子成对视频帧：单次 `try_send` 占用单个媒体队列槽位，
    /// 保证左右眼与 `frame_index` 要么成对入队发送，要么在队列满时成对丢弃并双目同打 IDR；
    /// 携带左右眼通道与双目关键帧标记，供写任务在 `awaiting_idr` 期间跳过旧 P 帧对。
    StereoPair {
        media_epoch: u64,
        left_channel: u8,
        right_channel: u8,
        is_keyframe: bool,
        left: Bytes,
        right: Bytes,
    },
    /// VR 优雅排空尾帧后的拆轨过渡控制帧序列（严格排在队列最后一帧 VR 视频帧之后按序刷出）。
    ExitControlFrames {
        media_epoch: u64,
        frames: Vec<Bytes>,
    },
}

impl MediaOutboundItem {
    pub const fn media_epoch(&self) -> u64 {
        match self {
            Self::Single { media_epoch, .. }
            | Self::VideoSingle { media_epoch, .. }
            | Self::StereoPair { media_epoch, .. }
            | Self::ExitControlFrames { media_epoch, .. } => *media_epoch,
        }
    }
}

/// TCP 出站媒体发送队列瞬时背压快照（供 ABR 控制器无锁采样）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SendQueueSnapshot {
    pub depth: usize,
    pub capacity: usize,
    pub total_dropped_frames: u64,
    pub max_wait_ms: u32,
}

/// 线程间共享的无锁发送队列背压指标、媒体出站世代与按视频通道的 `awaiting_idr` 状态位图（覆盖全 `u8` 通道范围）。
#[derive(Debug, Default)]
pub struct SendQueueMetrics {
    dropped_frames: AtomicU64,
    max_wait_ms: AtomicU32,
    awaiting_idr_mask: [AtomicU64; 4],
    dropped_stale_delta_frames: AtomicU64,
    media_epoch: AtomicU64,
    dropped_stale_epoch_items: AtomicU64,
}

impl SendQueueMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current_media_epoch(&self) -> u64 {
        self.media_epoch.load(Ordering::Acquire)
    }

    /// 递增出站媒体发送队列世代：此后 `writer_task` 从 `media_rx` 消费到旧世代项时一律直接丢弃。
    pub fn advance_media_epoch(&self) -> u64 {
        self.media_epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    pub fn is_media_epoch_current(&self, epoch: u64) -> bool {
        self.media_epoch.load(Ordering::Acquire) == epoch
    }

    pub fn record_stale_epoch_drop(&self) {
        self.dropped_stale_epoch_items
            .fetch_add(1, Ordering::AcqRel);
    }

    pub fn dropped_stale_epoch_items(&self) -> u64 {
        self.dropped_stale_epoch_items.load(Ordering::Acquire)
    }

    pub fn record_wait_ms(&self, wait_ms: u32) {
        if wait_ms > 0 {
            self.max_wait_ms.fetch_max(wait_ms, Ordering::AcqRel);
        }
    }

    pub fn record_drop(&self) {
        self.dropped_frames.fetch_add(1, Ordering::AcqRel);
    }

    /// 标记指定出站视频通道进入 `awaiting_idr` 态：`writer_task` 将跳过发送队列中排在新 IDR 之前的旧 Delta P 帧。
    pub fn mark_channel_awaiting_idr(&self, channel: u8) {
        let word = usize::from(channel >> 6);
        let bit = 1u64 << (channel & 63);
        self.awaiting_idr_mask[word].fetch_or(bit, Ordering::AcqRel);
    }

    pub fn is_channel_awaiting_idr(&self, channel: u8) -> bool {
        let word = usize::from(channel >> 6);
        let bit = 1u64 << (channel & 63);
        (self.awaiting_idr_mask[word].load(Ordering::Acquire) & bit) != 0
    }

    pub fn clear_channel_awaiting_idr(&self, channel: u8) {
        let word = usize::from(channel >> 6);
        let bit = 1u64 << (channel & 63);
        self.awaiting_idr_mask[word].fetch_and(!bit, Ordering::AcqRel);
    }

    pub fn record_stale_delta_drop(&self) {
        self.dropped_stale_delta_frames
            .fetch_add(1, Ordering::AcqRel);
    }

    pub fn dropped_stale_delta_frames(&self) -> u64 {
        self.dropped_stale_delta_frames.load(Ordering::Acquire)
    }

    pub fn take_snapshot(&self, depth: usize, capacity: usize) -> SendQueueSnapshot {
        SendQueueSnapshot {
            depth,
            capacity,
            total_dropped_frames: self.dropped_frames.load(Ordering::Acquire),
            max_wait_ms: self.max_wait_ms.swap(0, Ordering::AcqRel),
        }
    }
}

#[derive(Debug)]
pub struct ActiveTransportHandle {
    pub conn_id: ConnId,
    pub peer_addr: SocketAddr,
    pub(super) control_tx: Option<mpsc::Sender<ControlOutboundItem>>,
    pub(super) media_tx: Option<mpsc::Sender<MediaOutboundItem>>,
    pub(super) queue_metrics: Arc<SendQueueMetrics>,
    pub prc1_token: [u8; 8],
    pub initiated_outbound: bool,
    pub connection_id: Option<String>,
    pub peer_service_id: Option<String>,
    pub peer_device_id: Option<String>,
    pub peer_hmd_name: Option<String>,
    pub ch0_connect_peer_done: bool,
    pub pending_alloc_pico_connect_seq: Option<u32>,
    pub ch0_seq: u32,
    pub last_inbound_at: Instant,
    pub(super) reader_abort: AbortHandle,
    pub(super) writer_task: Option<JoinHandle<()>>,
    pub(super) keepalive_abort: AbortHandle,
}

impl ActiveTransportHandle {
    pub fn next_ch0_seq(&mut self) -> u32 {
        self.ch0_seq = self.ch0_seq.wrapping_add(1);
        if self.ch0_seq == 0 {
            self.ch0_seq = 1;
        }
        self.ch0_seq
    }

    /// 向高优控制通道投递已编码控制帧（Ch0 / Ch1 / `autoRatePanel`），不受媒体背压影响。
    pub fn try_send_control_raw(&self, frame_bytes: Bytes) -> bool {
        self.control_tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(ControlOutboundItem::Raw(frame_bytes)).is_ok())
    }

    /// 兼容调用别名：投递高优原始控制帧。
    pub fn try_send_raw(&self, frame_bytes: Bytes) -> bool {
        self.try_send_control_raw(frame_bytes)
    }

    /// 向高优控制通道投递写前采时间戳的 Ch0 `ClockSyncRequest`。
    pub fn try_send_clock_sync_request(&self, seq: u32) -> bool {
        self.control_tx.as_ref().is_some_and(|tx| {
            tx.try_send(ControlOutboundItem::ClockSyncRequest { seq })
                .is_ok()
        })
    }

    /// 向高优控制通道投递写前采 `t3` 时间戳的 Ch0 `ClockSyncResponse`。
    pub fn try_send_clock_sync_response(
        &self,
        ch0_seq: u32,
        sync_seq: u32,
        client_send_us: u64,
        server_recv_us: u64,
    ) -> bool {
        self.control_tx.as_ref().is_some_and(|tx| {
            tx.try_send(ControlOutboundItem::ClockSyncResponse {
                ch0_seq,
                sync_seq,
                client_send_us,
                server_recv_us,
            })
            .is_ok()
        })
    }

    /// 克隆可背压媒体出站发送通道供已授权的无线桌面/VR/下行音频任务推送媒体帧；
    /// 调用方必须在会话结束或 `flush_and_close` 前终止并丢弃所有克隆句柄。
    pub fn clone_media_sender(&self) -> Option<mpsc::Sender<MediaOutboundItem>> {
        self.media_tx.clone()
    }

    pub fn clone_queue_metrics(&self) -> Arc<SendQueueMetrics> {
        Arc::clone(&self.queue_metrics)
    }

    pub fn current_media_epoch(&self) -> u64 {
        self.queue_metrics.current_media_epoch()
    }

    pub fn advance_media_epoch(&self) -> u64 {
        self.queue_metrics.advance_media_epoch()
    }

    /// 标记指定出站视频通道等待关键帧恢复（写任务将立即跳过队列中排在新 IDR 前的旧 P 帧）。
    pub fn mark_video_channel_awaiting_idr(&self, channel: u8) {
        self.queue_metrics.mark_channel_awaiting_idr(channel);
    }

    pub fn snapshot_send_queue(&self) -> SendQueueSnapshot {
        let (depth, capacity) = self.media_tx.as_ref().map_or((0, 0), |tx| {
            let cap = tx.max_capacity();
            (cap.saturating_sub(tx.capacity()), cap)
        });
        self.queue_metrics.take_snapshot(depth, capacity)
    }

    /// 停服优雅收尾：先停止读与保活任务并释放控制与媒体发送端使写队列闭合，
    /// 在 `timeout` 内等待写任务把已入队的业务断开/拒绝报文刷入 TCP 套接字并半关闭写端，超时再中止。
    pub async fn flush_and_close(mut self, timeout: Duration) {
        self.keepalive_abort.abort();
        self.reader_abort.abort();
        drop(self.control_tx.take());
        drop(self.media_tx.take());
        if let Some(mut writer_task) = self.writer_task.take()
            && tokio::time::timeout(timeout, &mut writer_task)
                .await
                .is_err()
        {
            writer_task.abort();
        }
    }

    #[cfg(test)]
    pub(crate) fn mock_for_test(conn_id: ConnId) -> (Self, MockOutboundReceiver) {
        let (control_tx, control_rx) = mpsc::channel::<ControlOutboundItem>(128);
        let (media_tx, media_rx) = mpsc::channel::<MediaOutboundItem>(128);
        let queue_metrics = Arc::new(SendQueueMetrics::new());
        let reader_abort = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let keepalive_abort = tokio::spawn(std::future::pending::<()>()).abort_handle();
        (
            Self {
                conn_id,
                peer_addr: SocketAddr::from(([127, 0, 0, 1], 49999)),
                control_tx: Some(control_tx),
                media_tx: Some(media_tx),
                queue_metrics: Arc::clone(&queue_metrics),
                prc1_token: [0u8; 8],
                initiated_outbound: false,
                connection_id: None,
                peer_service_id: None,
                peer_device_id: None,
                peer_hmd_name: None,
                ch0_connect_peer_done: true,
                pending_alloc_pico_connect_seq: None,
                ch0_seq: 1,
                last_inbound_at: Instant::now(),
                reader_abort,
                writer_task: None,
                keepalive_abort,
            },
            MockOutboundReceiver {
                control_rx,
                media_rx,
                queue_metrics,
                pending_media_frames: VecDeque::new(),
            },
        )
    }
}

#[cfg(test)]
pub(crate) struct MockOutboundReceiver {
    control_rx: mpsc::Receiver<ControlOutboundItem>,
    media_rx: mpsc::Receiver<MediaOutboundItem>,
    queue_metrics: Arc<SendQueueMetrics>,
    pending_media_frames: VecDeque<Bytes>,
}

#[cfg(test)]
impl MockOutboundReceiver {
    pub(crate) fn try_recv(&mut self) -> Result<Bytes, mpsc::error::TryRecvError> {
        while let Ok(item) = self.control_rx.try_recv() {
            if let Some((mux, _)) = item.encode_just_before_write() {
                return Ok(mux);
            }
        }
        if let Some(frame) = self.pending_media_frames.pop_front() {
            return Ok(frame);
        }
        loop {
            match self.media_rx.try_recv() {
                Ok(item)
                    if !self
                        .queue_metrics
                        .is_media_epoch_current(item.media_epoch()) =>
                {
                    self.queue_metrics.record_stale_epoch_drop();
                    continue;
                }
                Ok(MediaOutboundItem::Single { frame, .. }) => return Ok(frame),
                Ok(MediaOutboundItem::VideoSingle { frame, .. }) => return Ok(frame),
                Ok(MediaOutboundItem::StereoPair { left, right, .. }) => {
                    self.pending_media_frames.push_back(right);
                    return Ok(left);
                }
                Ok(MediaOutboundItem::ExitControlFrames { frames, .. }) => {
                    let mut iter = frames.into_iter();
                    if let Some(first) = iter.next() {
                        self.pending_media_frames.extend(iter);
                        return Ok(first);
                    }
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
    }
}

impl Drop for ActiveTransportHandle {
    fn drop(&mut self) {
        self.reader_abort.abort();
        if let Some(writer_task) = self.writer_task.take() {
            writer_task.abort();
        }
        self.keepalive_abort.abort();
    }
}
