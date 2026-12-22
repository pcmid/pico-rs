use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use pico_protocol::frame::{Prc1Preamble, try_decode_mux_frame};
use socket2::SockRef;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use crate::connection_slot::ConnId;

use super::transport_handle::{
    ActiveTransportHandle, ControlOutboundItem, MediaOutboundItem, SendQueueMetrics,
    TransportInboundEvent,
};
use super::{
    DEFAULT_CONTROL_OUTBOUND_CAPACITY, DEFAULT_HEADSET_DIAL_TIMEOUT,
    DEFAULT_MEDIA_OUTBOUND_CAPACITY, DEFAULT_TCP_KEEPCNT, DEFAULT_TCP_KEEPIDLE_SECS,
    DEFAULT_TCP_KEEPINTVL_SECS, DEFAULT_TCP_USER_TIMEOUT_MS, STREAMING_TCP_DSCP_AF41_TOS,
};

/// 在显式超时保护下发起到头显的 TCP 建连，绝不无期限受内核 SYN 重传挂死。
pub async fn connect_headset_tcp_with_timeout(
    target: SocketAddr,
    dial_timeout: Duration,
) -> Result<TcpStream, std::io::Error> {
    if dial_timeout.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("TCP connect to headset {target} rejected zero dial_timeout"),
        ));
    }
    let stream = tokio::time::timeout(dial_timeout, TcpStream::connect(target))
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("TCP connect to headset {target} timed out after {dial_timeout:?}"),
            )
        })??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// 主动反向 TCP 拨号头显（带默认 `DEFAULT_HEADSET_DIAL_TIMEOUT` 超时）并立即发送 17 字节 `PRC1` 前导帧。
pub async fn dial_headset_tcp(
    conn_id: ConnId,
    target: SocketAddr,
    prc1_token: [u8; 8],
    keepalive_interval: Duration,
    inbound_tx: mpsc::Sender<TransportInboundEvent>,
) -> Result<ActiveTransportHandle, std::io::Error> {
    dial_headset_tcp_with_timeout(
        conn_id,
        target,
        prc1_token,
        keepalive_interval,
        DEFAULT_HEADSET_DIAL_TIMEOUT,
        inbound_tx,
    )
    .await
}

/// 带显式超时的主动反向 TCP 拨号头显。
pub async fn dial_headset_tcp_with_timeout(
    conn_id: ConnId,
    target: SocketAddr,
    prc1_token: [u8; 8],
    keepalive_interval: Duration,
    dial_timeout: Duration,
    inbound_tx: mpsc::Sender<TransportInboundEvent>,
) -> Result<ActiveTransportHandle, std::io::Error> {
    let stream = connect_headset_tcp_with_timeout(target, dial_timeout).await?;
    let handle = attach_tcp_stream(
        conn_id,
        stream,
        target,
        prc1_token,
        true,
        keepalive_interval,
        inbound_tx,
    );
    Ok(handle)
}

async fn write_all_or_report_closed(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    writer_tx: &mpsc::Sender<TransportInboundEvent>,
    conn_id: ConnId,
    chunk: &[u8],
) -> bool {
    if let Err(err) = writer.write_all(chunk).await {
        let _ = writer_tx
            .send(TransportInboundEvent::Closed {
                conn_id,
                reason: format!("TCP write error: {err}"),
            })
            .await;
        false
    } else {
        true
    }
}

/// 接管已建立的 TCP 连接，可选在首包发送 17 字节 `PRC1`。
pub fn attach_tcp_stream(
    conn_id: ConnId,
    stream: TcpStream,
    peer_addr: SocketAddr,
    prc1_token: [u8; 8],
    send_initial_prc1: bool,
    keepalive_interval: Duration,
    inbound_tx: mpsc::Sender<TransportInboundEvent>,
) -> ActiveTransportHandle {
    attach_tcp_stream_with_initial_buf(
        conn_id,
        stream,
        peer_addr,
        prc1_token,
        send_initial_prc1,
        keepalive_interval,
        inbound_tx,
        BytesMut::with_capacity(64 * 1024),
    )
}

/// 接管已建立并完成预检的 TCP 连接，保留预检缓冲中尚未消费的粘包字节。
#[allow(clippy::too_many_arguments)]
pub fn attach_tcp_stream_with_initial_buf(
    conn_id: ConnId,
    stream: TcpStream,
    peer_addr: SocketAddr,
    prc1_token: [u8; 8],
    send_initial_prc1: bool,
    keepalive_interval: Duration,
    inbound_tx: mpsc::Sender<TransportInboundEvent>,
    initial_buf: BytesMut,
) -> ActiveTransportHandle {
    configure_tcp_socket(&stream);
    let (mut reader, mut writer) = stream.into_split();
    let (control_tx, mut control_rx) =
        mpsc::channel::<ControlOutboundItem>(DEFAULT_CONTROL_OUTBOUND_CAPACITY);
    let (media_tx, mut media_rx) =
        mpsc::channel::<MediaOutboundItem>(DEFAULT_MEDIA_OUTBOUND_CAPACITY);

    if send_initial_prc1 {
        let preamble = Bytes::copy_from_slice(&Prc1Preamble::new(prc1_token).encode_frame());
        let _ = control_tx.try_send(ControlOutboundItem::Raw(preamble));
    }

    let reader_tx = inbound_tx.clone();
    let reader_abort = tokio::spawn(async move {
        let mut buf = initial_buf;
        let mut tmp = [0u8; 16 * 1024];
        loop {
            loop {
                match try_decode_mux_frame(&mut buf) {
                    Ok(Some(frame)) => {
                        if reader_tx
                            .send(TransportInboundEvent::Frame { conn_id, frame })
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        let _ = reader_tx
                            .send(TransportInboundEvent::Closed {
                                conn_id,
                                reason: format!("mux frame decode failed: {err}"),
                            })
                            .await;
                        return;
                    }
                }
            }
            match reader.read(&mut tmp).await {
                Ok(0) => {
                    let _ = reader_tx
                        .send(TransportInboundEvent::Closed {
                            conn_id,
                            reason: "TCP EOF".to_owned(),
                        })
                        .await;
                    break;
                }
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                }
                Err(err) => {
                    let _ = reader_tx
                        .send(TransportInboundEvent::Closed {
                            conn_id,
                            reason: format!("TCP read error: {err}"),
                        })
                        .await;
                    break;
                }
            }
        }
    })
    .abort_handle();

    let queue_metrics = Arc::new(SendQueueMetrics::new());
    let writer_queue_metrics = Arc::clone(&queue_metrics);
    let writer_tx = inbound_tx.clone();
    let writer_task = tokio::spawn(async move {
        let mut control_closed = false;
        let mut media_closed = false;
        while !control_closed || !media_closed {
            tokio::select! {
                biased;
                ctrl_opt = control_rx.recv(), if !control_closed => {
                    match ctrl_opt {
                        Some(ctrl_item) => {
                            if let Some((chunk, maybe_cs_sent)) = ctrl_item.encode_just_before_write() {
                                if let Some((seq, sent_at, t1_mono_us)) = maybe_cs_sent {
                                    let _ = writer_tx.try_send(TransportInboundEvent::ClockSyncSent {
                                        conn_id,
                                        seq,
                                        sent_at,
                                        t1_mono_us,
                                    });
                                }
                                if !write_all_or_report_closed(&mut writer, &writer_tx, conn_id, &chunk).await {
                                    return;
                                }
                            }
                        }
                        None => {
                            control_closed = true;
                        }
                    }
                }
                media_opt = media_rx.recv(), if !media_closed => {
                    match media_opt {
                        Some(item) => {
                            if !writer_queue_metrics.is_media_epoch_current(item.media_epoch()) {
                                writer_queue_metrics.record_stale_epoch_drop();
                                continue;
                            }
                            match item {
                                MediaOutboundItem::Single { frame: chunk, .. } => {
                                    if !write_all_or_report_closed(&mut writer, &writer_tx, conn_id, &chunk).await {
                                        return;
                                    }
                                }
                                MediaOutboundItem::VideoSingle {
                                    channel,
                                    is_keyframe,
                                    frame,
                                    ..
                                } => {
                                    if writer_queue_metrics.is_channel_awaiting_idr(channel) {
                                        if is_keyframe {
                                            writer_queue_metrics.clear_channel_awaiting_idr(channel);
                                        } else {
                                            writer_queue_metrics.record_stale_delta_drop();
                                            continue;
                                        }
                                    }
                                    if !write_all_or_report_closed(&mut writer, &writer_tx, conn_id, &frame).await {
                                        return;
                                    }
                                }
                                MediaOutboundItem::StereoPair {
                                    left_channel,
                                    right_channel,
                                    is_keyframe,
                                    left,
                                    right,
                                    ..
                                } => {
                                    if writer_queue_metrics.is_channel_awaiting_idr(left_channel)
                                        || writer_queue_metrics.is_channel_awaiting_idr(right_channel)
                                    {
                                        if is_keyframe {
                                            writer_queue_metrics.clear_channel_awaiting_idr(left_channel);
                                            writer_queue_metrics.clear_channel_awaiting_idr(right_channel);
                                        } else {
                                            writer_queue_metrics.record_stale_delta_drop();
                                            continue;
                                        }
                                    }
                                    if !write_all_or_report_closed(&mut writer, &writer_tx, conn_id, &left).await {
                                        return;
                                    }
                                    if !write_all_or_report_closed(&mut writer, &writer_tx, conn_id, &right).await {
                                        return;
                                    }
                                }
                                MediaOutboundItem::ExitControlFrames { frames, .. } => {
                                    for chunk in frames {
                                        if !write_all_or_report_closed(&mut writer, &writer_tx, conn_id, &chunk).await {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                        None => {
                            media_closed = true;
                        }
                    }
                }
            }
        }
        let _ = writer.flush().await;
        let _ = writer.shutdown().await;
    });

    let ka_tx = inbound_tx;
    let keepalive_abort = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(keepalive_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if ka_tx
                .send(TransportInboundEvent::KeepAliveTick { conn_id })
                .await
                .is_err()
            {
                break;
            }
        }
    })
    .abort_handle();

    ActiveTransportHandle {
        conn_id,
        peer_addr,
        control_tx: Some(control_tx),
        media_tx: Some(media_tx),
        queue_metrics,
        prc1_token,
        initiated_outbound: send_initial_prc1,
        connection_id: None,
        peer_service_id: None,
        peer_device_id: None,
        peer_hmd_name: None,
        ch0_connect_peer_done: false,
        pending_alloc_pico_connect_seq: None,
        ch0_seq: 0,
        last_inbound_at: Instant::now(),
        reader_abort,
        writer_task: Some(writer_task),
        keepalive_abort,
    }
}

pub(super) fn configure_tcp_socket(stream: &TcpStream) {
    let sock_ref = SockRef::from(stream);
    if let Err(err) = sock_ref.set_tcp_nodelay(true) {
        tracing::warn!(target: super::LOG_TARGET, %err, "failed to set TCP_NODELAY on session socket");
    }
    if let Err(err) = sock_ref.set_send_buffer_size(2 * 1024 * 1024) {
        tracing::warn!(target: super::LOG_TARGET, %err, "failed to set SO_SNDBUF on session socket");
    }
    if let Err(err) = sock_ref.set_recv_buffer_size(2 * 1024 * 1024) {
        tracing::warn!(target: super::LOG_TARGET, %err, "failed to set SO_RCVBUF on session socket");
    }

    let fd = stream.as_raw_fd();
    // 对齐官方 Windows 端抓包：设置 DSCP 34 (AF41, IP_TOS = 0x88) 启用 Wi-Fi WMM 优先调度，失败仅打 debug 日志不阻断连接
    match stream.local_addr() {
        Ok(SocketAddr::V6(_)) => set_sockopt_i32_debug(
            fd,
            libc::IPPROTO_IPV6,
            libc::IPV6_TCLASS,
            STREAMING_TCP_DSCP_AF41_TOS,
            "IPV6_TCLASS",
        ),
        _ => set_sockopt_i32_debug(
            fd,
            libc::IPPROTO_IP,
            libc::IP_TOS,
            STREAMING_TCP_DSCP_AF41_TOS,
            "IP_TOS",
        ),
    }
    set_sockopt_i32(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1, "SO_KEEPALIVE");
    #[cfg(target_os = "linux")]
    {
        set_sockopt_i32(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_KEEPIDLE,
            DEFAULT_TCP_KEEPIDLE_SECS,
            "TCP_KEEPIDLE",
        );
        set_sockopt_i32(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_KEEPINTVL,
            DEFAULT_TCP_KEEPINTVL_SECS,
            "TCP_KEEPINTVL",
        );
        set_sockopt_i32(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_KEEPCNT,
            DEFAULT_TCP_KEEPCNT,
            "TCP_KEEPCNT",
        );
        set_sockopt_i32(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_USER_TIMEOUT,
            DEFAULT_TCP_USER_TIMEOUT_MS,
            "TCP_USER_TIMEOUT",
        );
    }
}

fn set_sockopt_i32(
    fd: libc::c_int,
    level: libc::c_int,
    optname: libc::c_int,
    value: i32,
    name: &str,
) {
    // SAFETY: `fd` is a valid open socket owned by the active `TcpStream`, and `&raw const value`
    // points to a properly aligned `libc::c_int` whose size matches `size_of::<libc::c_int>()`.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            level,
            optname,
            (&raw const value).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        tracing::warn!(
            target: super::LOG_TARGET,
            option = name,
            value,
            %err,
            "failed to set TCP keepalive socket option"
        );
    }
}

fn set_sockopt_i32_debug(
    fd: libc::c_int,
    level: libc::c_int,
    optname: libc::c_int,
    value: i32,
    name: &str,
) {
    // SAFETY: `fd` is a valid open socket owned by the active `TcpStream`, and `&raw const value`
    // points to a properly aligned `libc::c_int` whose size matches `size_of::<libc::c_int>()`.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            level,
            optname,
            (&raw const value).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        tracing::debug!(
            target: super::LOG_TARGET,
            option = name,
            value,
            %err,
            "failed to set optional TCP QoS socket option"
        );
    }
}
