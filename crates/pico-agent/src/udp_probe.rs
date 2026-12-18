//! 阶段 2 `"PUPB"` 单播 UDP 链路探针后台任务。
//!
//! 严格按 `docs/STAGE2_PROTOCOL_SPEC.md` 第五节实现：
//! - 桌面模式：`10 Hz`（`100 ms` 周期）全 `64 B`（`flags = 0x0000`）；
//! - VR 双目模式：`13.5 Hz`（约 `74 ms` 周期）每 3 个 `64 B` 插入 1 个 `1,200 B` MTU 探针（`flags = 0x0100`）；
//! - 切分辨率重协商时复用本机 UDP 端口与 `probe_session_id`、`seq` 连续不归零，并无缝切换头显对端新端口，
//!   同时按对端新端口起点重置丢包率计算基线（`1 - Δrx_pkts / Δseq`）。

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use pico_ipc::time::MonotonicNs;
use pico_protocol::media::{
    PUPB_RESPONSE_LEN, UdpProbeRequest, UdpProbeResponse, compute_udp_probe_loss_ratio,
};
use rand::RngCore;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

/// 桌面模式探针发送周期（10 Hz）。
pub const DESKTOP_UDP_PROBE_INTERVAL: Duration = Duration::from_millis(100);
/// VR 模式探针发送周期（约 13.5 Hz）。
pub const VR_UDP_PROBE_INTERVAL: Duration = Duration::from_millis(74);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpProbeMode {
    Desktop,
    VrStereo,
}

impl UdpProbeMode {
    pub const fn interval(self) -> Duration {
        match self {
            Self::Desktop => DESKTOP_UDP_PROBE_INTERVAL,
            Self::VrStereo => VR_UDP_PROBE_INTERVAL,
        }
    }
}

/// 默认滑动丢包统计窗口大小（约 1.2~1.6 s 内的 `"PUPB"` 响应样本）。
pub const DEFAULT_UDP_PROBE_LOSS_WINDOW_SAMPLES: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UdpProbeStatsUpdate {
    pub rtt_us: u64,
    /// 自当前头显 UDP 端口起点的累计丢包率（`0.0..=1.0`）。
    pub loss_ratio: f32,
    /// 近期滑动窗口增量丢包率（`0.0..=1.0`，供 ABR 快速响应弱网并在恢复后迅速归零）。
    pub window_loss_ratio: f32,
    pub active: bool,
}

/// `"PUPB"` 近期滑动窗口丢包率计算器（纯逻辑，零时钟/I/O 依赖）。
#[derive(Clone, Debug)]
pub struct UdpProbeLossWindow {
    max_samples: usize,
    port_start_seq: u32,
    samples: VecDeque<(u32, u32)>,
}

impl Default for UdpProbeLossWindow {
    fn default() -> Self {
        Self::new(DEFAULT_UDP_PROBE_LOSS_WINDOW_SAMPLES)
    }
}

impl UdpProbeLossWindow {
    pub fn new(max_samples: usize) -> Self {
        let cap = max_samples.max(2);
        Self {
            max_samples: cap,
            port_start_seq: 0,
            samples: VecDeque::with_capacity(cap + 1),
        }
    }

    pub fn reset(&mut self, port_start_seq: u32) {
        self.port_start_seq = port_start_seq;
        self.samples.clear();
    }

    /// 记录一次 `"PUPB"` 响应 `(echo_seq, rx_cumulative_pkts)`，返回 `(cumulative_loss_ratio, window_loss_ratio)`。
    pub fn record(&mut self, echo_seq: u32, rx_cumulative_pkts: u32) -> (f32, f32) {
        let cumulative_delta_seq = echo_seq.saturating_sub(self.port_start_seq);
        let cumulative_loss =
            compute_udp_probe_loss_ratio(cumulative_delta_seq, rx_cumulative_pkts);

        // 若序号回退（乱序旧包）或对端累计收包计数重置，避免窗口污染。
        if let Some(&(last_seq, last_rx)) = self.samples.back() {
            if echo_seq < last_seq {
                return (cumulative_loss, self.current_window_loss(cumulative_loss));
            }
            if rx_cumulative_pkts < last_rx {
                self.samples.clear();
            }
        }

        self.samples.push_back((echo_seq, rx_cumulative_pkts));
        while self.samples.len() > self.max_samples {
            self.samples.pop_front();
        }

        let window_loss = self.current_window_loss(cumulative_loss);
        (cumulative_loss, window_loss)
    }

    fn current_window_loss(&self, fallback: f32) -> f32 {
        let (Some(&(first_seq, first_rx)), Some(&(last_seq, last_rx))) =
            (self.samples.front(), self.samples.back())
        else {
            return fallback;
        };
        if self.samples.len() < 2 || last_seq <= first_seq || last_rx < first_rx {
            return fallback;
        }
        let delta_seq = last_seq - first_seq;
        let delta_rx = last_rx - first_rx;
        compute_udp_probe_loss_ratio(delta_seq, delta_rx)
    }
}

pub fn generate_probe_session_id() -> u64 {
    let mut id = 0u64;
    while id == 0 {
        id = rand::rng().next_u64();
    }
    id
}

/// 活跃 `"PUPB"` 单播 UDP 探针控制句柄（`Drop` 时自动关闭后台任务与本地端口）。
pub struct UdpProbeHandle {
    local_port: u16,
    probe_session_id: u64,
    peer_tx: watch::Sender<Option<SocketAddr>>,
    mode_tx: watch::Sender<UdpProbeMode>,
    stop_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl UdpProbeHandle {
    /// 同步绑定本地 UDP 探针端口（立即可用真实 `local_port` 填入 `SetStreamingSessionParamRequest`），
    /// 若当前处于 Tokio 运行时上下文则立即拉起异步 `"PUPB"` 收发循环。
    pub fn bind_sync_for_peer_ip(
        peer_ip: IpAddr,
        probe_session_id: u64,
        mode: UdpProbeMode,
        stats_tx: mpsc::Sender<UdpProbeStatsUpdate>,
    ) -> Result<Self, io::Error> {
        let bind_ip = if peer_ip.is_loopback() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        };
        let std_sock = std::net::UdpSocket::bind(SocketAddr::new(bind_ip, 0))?;
        let local_port = std_sock.local_addr()?.port();
        std_sock.set_nonblocking(true)?;

        let (peer_tx, peer_rx) = watch::channel::<Option<SocketAddr>>(None);
        let (mode_tx, mode_rx) = watch::channel::<UdpProbeMode>(mode);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();

        let task = match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let _enter = handle.enter();
                let socket = UdpSocket::from_std(std_sock)?;
                Some(handle.spawn(run_udp_probe_loop(
                    socket,
                    probe_session_id,
                    peer_rx,
                    mode_rx,
                    stop_rx,
                    stats_tx,
                )))
            }
            Err(_) => None,
        };

        Ok(Self {
            local_port,
            probe_session_id,
            peer_tx,
            mode_tx,
            stop_tx: Some(stop_tx),
            task,
        })
    }

    pub async fn bind_for_peer_ip(
        peer_ip: IpAddr,
        probe_session_id: u64,
        mode: UdpProbeMode,
        stats_tx: mpsc::Sender<UdpProbeStatsUpdate>,
    ) -> Result<Self, io::Error> {
        let bind_ip = if peer_ip.is_loopback() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        };
        let socket = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
        let local_port = socket.local_addr()?.port();

        let (peer_tx, peer_rx) = watch::channel::<Option<SocketAddr>>(None);
        let (mode_tx, mode_rx) = watch::channel::<UdpProbeMode>(mode);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();

        let task = tokio::spawn(run_udp_probe_loop(
            socket,
            probe_session_id,
            peer_rx,
            mode_rx,
            stop_rx,
            stats_tx,
        ));

        Ok(Self {
            local_port,
            probe_session_id,
            peer_tx,
            mode_tx,
            stop_tx: Some(stop_tx),
            task: Some(task),
        })
    }

    pub const fn local_port(&self) -> u16 {
        self.local_port
    }

    pub const fn probe_session_id(&self) -> u64 {
        self.probe_session_id
    }

    /// 绑定或切换头显侧新 UDP 探针目标端口（保持本机端口、`probe_session_id` 与递增 `seq` 不断流）。
    pub fn set_peer_target(&self, peer_addr: SocketAddr) {
        let _ = self.peer_tx.send(Some(peer_addr));
    }

    pub fn set_mode(&self, mode: UdpProbeMode) {
        let _ = self.mode_tx.send(mode);
    }

    pub async fn stop(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
        }
    }
}

impl Drop for UdpProbeHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn run_udp_probe_loop(
    socket: UdpSocket,
    probe_session_id: u64,
    mut peer_rx: watch::Receiver<Option<SocketAddr>>,
    mut mode_rx: watch::Receiver<UdpProbeMode>,
    mut stop_rx: oneshot::Receiver<()>,
    stats_tx: mpsc::Sender<UdpProbeStatsUpdate>,
) {
    let mut seq: u32 = 0;
    let mut current_peer: Option<SocketAddr> = *peer_rx.borrow();
    let mut current_mode: UdpProbeMode = *mode_rx.borrow();
    // 记录头显切到当前端口前的起始 seq 与近期滑动窗口，便于同时计算累计与窗口增量丢包率
    let mut loss_window = UdpProbeLossWindow::default();
    let mut sent_instants: BTreeMap<u32, Instant> = BTreeMap::new();
    let mut recv_buf = [0u8; 256];
    let mut ticker = tokio::time::interval(current_mode.interval());
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = &mut stop_rx => {
                break;
            }
            changed = peer_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let next_peer = *peer_rx.borrow_and_update();
                if next_peer != current_peer {
                    current_peer = next_peer;
                    loss_window.reset(seq);
                    sent_instants.clear();
                }
            }
            changed = mode_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let next_mode = *mode_rx.borrow_and_update();
                if next_mode != current_mode {
                    current_mode = next_mode;
                    ticker = tokio::time::interval(current_mode.interval());
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                }
            }
            _ = ticker.tick() => {
                let Some(peer_addr) = current_peer else {
                    continue;
                };
                seq = seq.wrapping_add(1);
                if seq == 0 {
                    seq = 1;
                }
                let mtu_probe =
                    matches!(current_mode, UdpProbeMode::VrStereo) && seq.is_multiple_of(4);
                let req = UdpProbeRequest {
                    probe_session_id,
                    seq,
                    pc_send_ts_ms: MonotonicNs::now_non_negative_us() / 1_000,
                    mtu_probe,
                };
                let encoded = req.encode();
                if socket.send_to(&encoded, peer_addr).await.is_ok() {
                    sent_instants.insert(seq, Instant::now());
                    while sent_instants.len() > 64 {
                        if let Some(&oldest) = sent_instants.keys().next() {
                            sent_instants.remove(&oldest);
                        }
                    }
                }
            }
            recv_res = socket.recv_from(&mut recv_buf) => {
                let Ok((n, _from)) = recv_res else {
                    continue;
                };
                if n != PUPB_RESPONSE_LEN {
                    continue;
                }
                let Ok(resp) = UdpProbeResponse::decode(&recv_buf[..n]) else {
                    continue;
                };
                if resp.probe_session_id != probe_session_id {
                    continue;
                }
                let rtt_us = sent_instants
                    .remove(&resp.echo_seq)
                    .map_or(0, |sent| sent.elapsed().as_micros() as u64);
                let (loss_ratio, window_loss_ratio) =
                    loss_window.record(resp.echo_seq, resp.rx_cumulative_pkts);
                let _ = stats_tx.try_send(UdpProbeStatsUpdate {
                    rtt_us,
                    loss_ratio,
                    window_loss_ratio,
                    active: true,
                });
            }
        }
    }

    let _ = stats_tx.try_send(UdpProbeStatsUpdate {
        rtt_us: 0,
        loss_ratio: 0.0,
        window_loss_ratio: 0.0,
        active: false,
    });
}
