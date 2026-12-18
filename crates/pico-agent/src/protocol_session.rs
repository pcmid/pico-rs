use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use pico_ipc::control::StreamingSettings;
use pico_ipc::time::{MonotonicNs, WallUnixMs};
use pico_protocol::ch0::{
    CMD_CLOCK_SYNC, CMD_CONNECT_PEER_SERVICE, CMD_KEEP_ALIVE, CMD_PROCESS_SERVICE_REQUEST,
    Ch0Packet, SWITCH_NAME_PICO_CONNECT, build_allocate_switch_channel_request,
    build_allocate_switch_channel_response, build_clock_sync_request, build_clock_sync_response,
    build_connect_peer_service_response, build_keep_alive_response, compute_ntp_offset_ns,
    decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::config::{
    HostConnectPolicy, VerificationMode, encode_full_wire_config_for_mode,
};
use pico_protocol::device::friendly_headset_name;
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, CHANNEL_PREAMBLE, MuxFrame, Prc1Preamble,
    try_decode_mux_frame,
};
use pico_protocol::messages::{
    ApplyConnectPermissionResponse, ClockSyncRequest, ClockSyncResponse,
    ConnectPeerServiceRequest, ConnectPeerServiceResponse, ConnectToExternalDeviceResponse,
    ConnectionType, DEFAULT_APP_VERSION_CODE, DEFAULT_APP_VERSION_NAME, DEFAULT_SERVICE_VERSION,
    DeviceInfo, KeepAliveMessage, PicoConnectAppInfo, PicoConnectState,
    RESULT_CODE_INIT_CONNECT_PERMISSION, RESULT_CODE_INVALID_PEER_CONNECT_STATE,
    ResetConnectPermissionEvent, RpcResult, ServiceInfo, ServiceType,
};
use prost::Message as _;
use rand::RngCore;
use socket2::SockRef;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinHandle};

use crate::connection_slot::ConnId;
use crate::discovery::local_hostname;

/// 默认 Ch0 保活周期（1 Hz，与阶段 1 实测一致）。
pub const DEFAULT_CH0_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);

/// 稳态 Ch0 `ClockSyncRequest` 发送周期（10 秒 / 0.1 Hz，对齐官方 `clock_synchronization.cpp`）。
pub const CLOCK_SYNC_STEADY_INTERVAL: Duration = Duration::from_secs(10);

/// 建连初期快速收敛的 `ClockSyncRequest` 样本数（前 3 次按保活节拍快速采样，之后切至 10 秒稳态周期）。
pub const CLOCK_SYNC_INITIAL_BURST_SAMPLES: u64 = 3;

/// 入站 TCP 连接在替换活跃会话前完成 `PRC1` + 首条 `Ch0` 握手帧预检的超时上限。
pub const DEFAULT_INBOUND_HANDSHAKE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// 流媒体 TCP 套接字 DSCP 34 (AF41) 对应的 `IP_TOS` / `IPV6_TCLASS` 字节值 (`34 << 2 = 0x88`)。
pub const STREAMING_TCP_DSCP_AF41_TOS: i32 = 0x88;

/// Linux 内核 TCP 半开检测参数（总探测耗时约 13s，未确认写超时 15s）。
pub const DEFAULT_TCP_KEEPIDLE_SECS: i32 = 5;
pub const DEFAULT_TCP_KEEPINTVL_SECS: i32 = 2;
pub const DEFAULT_TCP_KEEPCNT: i32 = 4;
pub const DEFAULT_TCP_USER_TIMEOUT_MS: i32 = 15_000;

/// 应用层会话入站静默超时阈值：连续超过该时长未收到对端任何 TCP 帧时主动断连清理。
pub const DEFAULT_SESSION_INBOUND_TIMEOUT: Duration = Duration::from_secs(15);

/// 主动反向 TCP 拨号头显的默认连接超时上限，防止不可达地址无限期挂死拨号任务。
pub const DEFAULT_HEADSET_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// 高优控制出站队列与可背压媒体出站队列容量。
pub const DEFAULT_CONTROL_OUTBOUND_CAPACITY: usize = 256;
pub const DEFAULT_MEDIA_OUTBOUND_CAPACITY: usize = 256;

/// 使用 `rand` 生成 8 字节 `PRC1` 重连令牌。
pub fn generate_prc1_token() -> [u8; 8] {
    let mut token = [0u8; 8];
    rand::rng().fill_bytes(&mut token);
    token
}

pub fn build_host_device_info(service_id: &str) -> DeviceInfo {
    DeviceInfo {
        device_id: service_id.to_owned(),
        device_name: local_hostname(),
        // S10 / S10b 实证：头显端仅在 PC 上报 "Windows" / "win32" 时解锁桌面 + VR 双模式入口
        device_os_type: "Windows".to_owned(),
        device_version: "20.6.7".to_owned(),
    }
}

pub fn build_host_service_info(service_id: &str) -> ServiceInfo {
    ServiceInfo {
        service_id: service_id.to_owned(),
        service_name: local_hostname(),
        service_version: DEFAULT_SERVICE_VERSION.to_owned(),
        service_type: ServiceType::StreamingServiceMrExternal.as_i32(),
    }
}

pub fn build_host_app_info() -> PicoConnectAppInfo {
    build_host_app_info_with_gpu(None)
}

pub fn build_host_app_info_with_gpu(gpu_name: Option<&str>) -> PicoConnectAppInfo {
    PicoConnectAppInfo {
        app_version_code: DEFAULT_APP_VERSION_CODE,
        app_version_name: DEFAULT_APP_VERSION_NAME.to_owned(),
        platform_type: "win32".to_owned(),
        platform_version_name: "Windows 10.0.22631".to_owned(),
        cpu_model: std::env::consts::ARCH.to_owned(),
        memory_size: String::new(),
        graphics_card: gpu_name.unwrap_or_default().to_owned(),
    }
}

// =============================================================================
// 严格基于单调时钟（`MonotonicNs` + `Instant`）的四时间戳 ClockSync 同步跟踪器
// =============================================================================

/// Sliding window capacity for minimum-RTT clock offset estimation.
pub const CLOCK_SYNC_WINDOW_SIZE: usize = 16;
/// Early convergence sample budget during which lower-RTT samples fast-correct both the aligned
/// offset and initial drift anchor (eliminating false steady-state drift caused by a jittery first packet).
const CLOCK_SYNC_EARLY_CONVERGENCE_SAMPLES: u64 = 8;
/// Steady-state EWMA smoothing gain (`1/8`) pulling `aligned_offset_ns` toward the window's min-RTT sample.
const CLOCK_SYNC_EWMA_ALPHA: f64 = 0.125;
/// Step-jump detection threshold (`50 ms` in nanoseconds) for sleep/resume or peer clock re-anchoring.
pub const CLOCK_SYNC_STEP_THRESHOLD_NS: i64 = 50_000_000;
/// Number of consecutive samples beyond `CLOCK_SYNC_STEP_THRESHOLD_NS` required to confirm a step re-anchor.
const CLOCK_SYNC_STEP_CONFIRM_COUNT: u8 = 2;

#[derive(Clone, Copy, Debug)]
struct PendingClockSync {
    sent_at: Instant,
    t1_mono_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockSyncMeasurement {
    pub seq: u32,
    /// Raw single-packet NTP offset (`hmd_mono - host_mono`, in ns).
    pub ntp_offset_ns: i64,
    /// Smoothed aligned monotonic clock baseline offset (`hmd_mono - host_mono`, in ns).
    pub aligned_offset_ns: i64,
    /// Post-alignment residual offset (`ntp_offset_ns - aligned_offset_ns`, sub-millisecond steady state).
    pub residual_offset_ns: i64,
    /// Cumulative monotonic clock drift (`aligned_offset_ns - initial_min_rtt_anchor_ns`, in ns).
    pub clock_drift_ns: i64,
    pub rtt_us: u64,
}

#[derive(Debug)]
pub struct ClockSyncTracker {
    next_seq: u32,
    pending: BTreeMap<u32, PendingClockSync>,
    /// Ring buffer of recent `(rtt_us, raw_ntp_offset_ns)` samples (up to `CLOCK_SYNC_WINDOW_SIZE`).
    window: VecDeque<(u64, i64)>,
    aligned_offset_ns: Option<i64>,
    baseline_offset_ns: Option<i64>,
    baseline_rtt_us: u64,
    sample_count: u64,
    steady_interval: Duration,
    last_outbound_at: Option<Instant>,
    step_jump_candidates: Vec<(u64, i64)>,
    last_measurement: Option<ClockSyncMeasurement>,
}

impl Default for ClockSyncTracker {
    fn default() -> Self {
        Self {
            next_seq: 0,
            pending: BTreeMap::new(),
            window: VecDeque::new(),
            aligned_offset_ns: None,
            baseline_offset_ns: None,
            baseline_rtt_us: 0,
            sample_count: 0,
            steady_interval: CLOCK_SYNC_STEADY_INTERVAL,
            last_outbound_at: None,
            step_jump_candidates: Vec::new(),
            last_measurement: None,
        }
    }
}

impl ClockSyncTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_steady_interval(&mut self, interval: Duration) {
        self.steady_interval = interval;
    }

    /// 判断当前时刻是否应当发送下一条 `ClockSyncRequest`：
    /// 建连初期前 3 个样本快速测量，稳态后按 `steady_interval`（默认 10 秒）发送 1 次（对齐官方 `clock_synchronization.cpp`）。
    pub fn should_send_outbound(&self, now: Instant) -> bool {
        if self.sample_count < CLOCK_SYNC_INITIAL_BURST_SAMPLES {
            return true;
        }
        match self.last_outbound_at {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= self.steady_interval,
        }
    }

    /// 记录一次出站 `ClockSyncRequest`，采样 `Instant::now()`（用于 RTT）与 `MonotonicNs` 微秒（线缆 `t1`）。
    pub fn record_outbound_with_seq(&mut self, seq: u32) -> u64 {
        let t1_mono_us = MonotonicNs::now_non_negative_us();
        self.record_outbound_with_seq_and_t1(seq, t1_mono_us);
        t1_mono_us
    }

    /// 以显式单调时钟微秒 `t1_mono_us` 记录出站同步请求（供单元测试构造确定性四时间戳场景）。
    pub fn record_outbound_with_seq_and_t1(&mut self, seq: u32, t1_mono_us: u64) {
        self.record_outbound_with_seq_and_timestamps(seq, Instant::now(), t1_mono_us);
    }

    /// 预登记待发送的 `ClockSyncRequest` 序号，待 TCP 写任务真正写入套接字前由 `update_sent_timestamps` 覆写精确写前时刻。
    pub fn reserve_outbound_seq(&mut self, seq: u32) {
        self.record_outbound_with_seq(seq);
    }

    /// 用 TCP 写任务在 `write_all` 前即时采样的单调时刻覆写挂起项，彻底消除发送队列排队耗时对 `t1` 与 RTT 的污染。
    pub fn update_sent_timestamps(&mut self, seq: u32, sent_at: Instant, t1_mono_us: u64) {
        if let Some(entry) = self.pending.get_mut(&seq) {
            entry.sent_at = sent_at;
            entry.t1_mono_us = t1_mono_us;
        }
    }

    fn record_outbound_with_seq_and_timestamps(
        &mut self,
        seq: u32,
        sent_at: Instant,
        t1_mono_us: u64,
    ) {
        self.last_outbound_at = Some(sent_at);
        self.pending.insert(
            seq,
            PendingClockSync {
                sent_at,
                t1_mono_us,
            },
        );
        while self.pending.len() > 64 {
            if let Some(&oldest_key) = self.pending.keys().next() {
                self.pending.remove(&oldest_key);
            }
        }
    }

    pub fn record_outbound(&mut self) -> (u32, u64) {
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.next_seq == 0 {
            self.next_seq = 1;
        }
        let seq = self.next_seq;
        let t1 = self.record_outbound_with_seq(seq);
        (seq, t1)
    }

    /// 收到 `ClockSyncResponse` 时按本机单调时钟 `t4` 计算原始偏移、平滑对齐偏移、残余偏移、漂移与 RTT。
    pub fn complete_inbound(
        &mut self,
        seq: u32,
        t1_wire_us: u64,
        t2_server_recv_us: u64,
        t3_server_send_us: u64,
    ) -> Option<ClockSyncMeasurement> {
        let t4 = MonotonicNs::now_non_negative_us();
        self.complete_inbound_at_t4(seq, t1_wire_us, t2_server_recv_us, t3_server_send_us, t4)
    }

    fn min_rtt_sample_in_window(&self) -> Option<(u64, i64)> {
        let mut best: Option<(u64, i64)> = None;
        for &(rtt, off) in &self.window {
            match best {
                // Prefer strictly smaller RTT; on equal RTT prefer the fresher sample.
                Some((best_rtt, _)) if rtt > best_rtt => {}
                _ => best = Some((rtt, off)),
            }
        }
        best
    }

    /// 以显式本机单调时钟接收微秒 `t4_client_recv_us` 完成四时间戳计算（供确定性测试复用）。
    pub fn complete_inbound_at_t4(
        &mut self,
        seq: u32,
        t1_wire_us: u64,
        t2_server_recv_us: u64,
        t3_server_send_us: u64,
        t4_client_recv_us: u64,
    ) -> Option<ClockSyncMeasurement> {
        let entry = self.pending.remove(&seq)?;
        let t1 = if t1_wire_us != 0 {
            t1_wire_us
        } else {
            entry.t1_mono_us
        };
        let elapsed_us = if t4_client_recv_us >= t1 {
            t4_client_recv_us - t1
        } else {
            entry.sent_at.elapsed().as_micros() as u64
        };
        let server_proc_us = t3_server_send_us.saturating_sub(t2_server_recv_us);
        let rtt_us = if server_proc_us <= elapsed_us {
            elapsed_us - server_proc_us
        } else {
            elapsed_us
        };

        let ntp_offset_ns =
            compute_ntp_offset_ns(t1, t2_server_recv_us, t3_server_send_us, t4_client_recv_us);
        self.sample_count = self.sample_count.saturating_add(1);

        let aligned_offset_ns = match self.aligned_offset_ns {
            None => {
                self.window.clear();
                self.window.push_back((rtt_us, ntp_offset_ns));
                self.aligned_offset_ns = Some(ntp_offset_ns);
                self.baseline_offset_ns = Some(ntp_offset_ns);
                self.baseline_rtt_us = rtt_us;
                self.step_jump_candidates.clear();
                ntp_offset_ns
            }
            Some(cur_aligned) => {
                if ntp_offset_ns.abs_diff(cur_aligned) > (CLOCK_SYNC_STEP_THRESHOLD_NS as u64) {
                    // Check whether consecutive samples confirm a genuine monotonic clock step
                    // (e.g. host/HMD sleep-resume or reconnect), while staying immune to a single outlier spike.
                    let consistent_with_prev =
                        self.step_jump_candidates
                            .last()
                            .is_none_or(|&(_, prev_off)| {
                                ntp_offset_ns.abs_diff(prev_off)
                                    <= (CLOCK_SYNC_STEP_THRESHOLD_NS as u64)
                            });
                    if !consistent_with_prev {
                        self.step_jump_candidates.clear();
                    }
                    self.step_jump_candidates.push((rtt_us, ntp_offset_ns));

                    if self.step_jump_candidates.len() >= usize::from(CLOCK_SYNC_STEP_CONFIRM_COUNT)
                    {
                        let mut best_step = self.step_jump_candidates[0];
                        for &cand in &self.step_jump_candidates[1..] {
                            if cand.0 <= best_step.0 {
                                best_step = cand;
                            }
                        }
                        self.window.clear();
                        for &cand in &self.step_jump_candidates {
                            self.window.push_back(cand);
                        }
                        self.step_jump_candidates.clear();
                        let reanchored = best_step.1;
                        self.aligned_offset_ns = Some(reanchored);
                        self.baseline_offset_ns = Some(reanchored);
                        self.baseline_rtt_us = best_step.0;
                        reanchored
                    } else {
                        // Single outlier spike: keep existing smoothed baseline intact without
                        // polluting the sliding window unless confirmed by the next sample.
                        cur_aligned
                    }
                } else {
                    self.step_jump_candidates.clear();
                    self.window.push_back((rtt_us, ntp_offset_ns));
                    while self.window.len() > CLOCK_SYNC_WINDOW_SIZE {
                        self.window.pop_front();
                    }
                    let (min_rtt_us, min_rtt_offset_ns) = self
                        .min_rtt_sample_in_window()
                        .unwrap_or((rtt_us, ntp_offset_ns));

                    let next_aligned = if self.sample_count <= CLOCK_SYNC_EARLY_CONVERGENCE_SAMPLES
                        && min_rtt_us < self.baseline_rtt_us
                    {
                        // Fast early convergence: replace jittery initial first-packet estimate and
                        // anchor as soon as a cleaner lower-RTT packet arrives.
                        self.baseline_offset_ns = Some(min_rtt_offset_ns);
                        self.baseline_rtt_us = min_rtt_us;
                        min_rtt_offset_ns
                    } else {
                        let diff = min_rtt_offset_ns.saturating_sub(cur_aligned);
                        let step = ((diff as f64) * CLOCK_SYNC_EWMA_ALPHA).round() as i64;
                        if step == 0 && diff != 0 {
                            cur_aligned.saturating_add(diff.signum())
                        } else {
                            cur_aligned.saturating_add(step)
                        }
                    };
                    self.aligned_offset_ns = Some(next_aligned);
                    next_aligned
                }
            }
        };

        let residual_offset_ns = ntp_offset_ns.saturating_sub(aligned_offset_ns);
        let clock_drift_ns = match self.baseline_offset_ns {
            Some(baseline) => aligned_offset_ns.saturating_sub(baseline),
            None => {
                self.baseline_offset_ns = Some(aligned_offset_ns);
                self.baseline_rtt_us = rtt_us;
                0
            }
        };

        let measurement = ClockSyncMeasurement {
            seq,
            ntp_offset_ns,
            aligned_offset_ns,
            residual_offset_ns,
            clock_drift_ns,
            rtt_us,
        };
        self.last_measurement = Some(measurement);
        Some(measurement)
    }

    pub const fn is_synced(&self) -> bool {
        self.aligned_offset_ns.is_some()
    }

    pub const fn sample_count(&self) -> u64 {
        self.sample_count
    }

    pub const fn aligned_offset_ns(&self) -> Option<i64> {
        self.aligned_offset_ns
    }

    pub const fn baseline_offset_ns(&self) -> Option<i64> {
        self.baseline_offset_ns
    }

    pub fn residual_offset_ns(&self) -> i64 {
        self.last_measurement.map_or(0, |m| m.residual_offset_ns)
    }

    pub fn clock_drift_ns(&self) -> i64 {
        self.last_measurement.map_or(0, |m| m.clock_drift_ns)
    }

    pub const fn last_measurement(&self) -> Option<ClockSyncMeasurement> {
        self.last_measurement
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.window.clear();
        self.aligned_offset_ns = None;
        self.baseline_offset_ns = None;
        self.baseline_rtt_us = 0;
        self.sample_count = 0;
        self.last_outbound_at = None;
        self.step_jump_candidates.clear();
        self.last_measurement = None;
    }
}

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
#[derive(Clone, Debug)]
pub enum MediaOutboundItem {
    /// 非视频单帧媒体 `MuxFrame`（下行 10 ms 裸 PCM 音频帧等，不受视频 `awaiting_idr` 丢帧影响）。
    Single(Bytes),
    /// 单路视频帧（桌面 HEVC）：携带出站通道与关键帧标记，供写任务在 `awaiting_idr` 期间直接丢弃队列中已积压的旧 P 帧。
    VideoSingle {
        channel: u8,
        is_keyframe: bool,
        frame: Bytes,
    },
    /// VR 双目同 `frame_index` 原子成对视频帧：单次 `try_send` 占用单个媒体队列槽位，
    /// 保证左右眼与 `frame_index` 要么成对入队发送，要么在队列满时成对丢弃并双目同打 IDR；
    /// 携带左右眼通道与双目关键帧标记，供写任务在 `awaiting_idr` 期间跳过旧 P 帧对。
    StereoPair {
        left_channel: u8,
        right_channel: u8,
        is_keyframe: bool,
        left: Bytes,
        right: Bytes,
    },
    /// VR 优雅排空尾帧后的拆轨过渡控制帧序列（严格排在队列最后一帧 VR 视频帧之后按序刷出）。
    ExitControlFrames(Vec<Bytes>),
}

/// TCP 出站媒体发送队列瞬时背压快照（供 ABR 控制器无锁采样）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SendQueueSnapshot {
    pub depth: usize,
    pub capacity: usize,
    pub total_dropped_frames: u64,
    pub max_wait_ms: u32,
}

/// 线程间共享的无锁发送队列背压指标与按视频通道的 `awaiting_idr` 状态位图（覆盖全 `u8` 通道范围）。
#[derive(Debug, Default)]
pub struct SendQueueMetrics {
    dropped_frames: AtomicU64,
    max_wait_ms: AtomicU32,
    awaiting_idr_mask: [AtomicU64; 4],
    dropped_stale_delta_frames: AtomicU64,
}

impl SendQueueMetrics {
    pub fn new() -> Self {
        Self::default()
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
    control_tx: Option<mpsc::Sender<ControlOutboundItem>>,
    media_tx: Option<mpsc::Sender<MediaOutboundItem>>,
    queue_metrics: Arc<SendQueueMetrics>,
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
    reader_abort: AbortHandle,
    writer_task: Option<JoinHandle<()>>,
    keepalive_abort: AbortHandle,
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
        let reader_abort = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let keepalive_abort = tokio::spawn(std::future::pending::<()>()).abort_handle();
        (
            Self {
                conn_id,
                peer_addr: SocketAddr::from(([127, 0, 0, 1], 49999)),
                control_tx: Some(control_tx),
                media_tx: Some(media_tx),
                queue_metrics: Arc::new(SendQueueMetrics::new()),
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
                pending_media_frames: VecDeque::new(),
            },
        )
    }
}

#[cfg(test)]
pub(crate) struct MockOutboundReceiver {
    control_rx: mpsc::Receiver<ControlOutboundItem>,
    media_rx: mpsc::Receiver<MediaOutboundItem>,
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
        match self.media_rx.try_recv() {
            Ok(MediaOutboundItem::Single(b)) => Ok(b),
            Ok(MediaOutboundItem::VideoSingle { frame, .. }) => Ok(frame),
            Ok(MediaOutboundItem::StereoPair { left, right, .. }) => {
                self.pending_media_frames.push_back(right);
                Ok(left)
            }
            Ok(MediaOutboundItem::ExitControlFrames(frames)) => {
                let mut iter = frames.into_iter();
                if let Some(first) = iter.next() {
                    self.pending_media_frames.extend(iter);
                    Ok(first)
                } else {
                    Err(mpsc::error::TryRecvError::Empty)
                }
            }
            Err(err) => Err(err),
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

/// 当前受保护主会话的只读身份快照（`Authorized` 或 `AwaitingWirelessConfirm` 且未静默超时）。
#[derive(Clone, Debug)]
pub struct GuardedSessionInfo {
    /// 当前会话状态码：`PicoConnectState::Connected (2)` 或 `PicoConnectState::Connecting (1)`。
    pub state_type: i32,
    pub peer_service_id: Option<String>,
    pub peer_device_id: Option<String>,
    pub last_prc1_token: Option<[u8; 8]>,
}

/// 传递给独立入站预检任务的主机配置与受保护会话快照（只读拷贝，预检任务全程不触碰主状态机）。
#[derive(Clone, Debug)]
pub struct InboundProbeContext {
    pub host_service_id: String,
    pub host_gpu_name: Option<String>,
    pub connect_policy: HostConnectPolicy,
    pub streaming_settings: StreamingSettings,
    pub guarded_session: Option<GuardedSessionInfo>,
}

/// 在受保护态下由独立预检任务代为完成 Ch0 握手后移交给主状态机的状态载体。
#[derive(Clone, Debug)]
pub struct PreHandshakedInboundState {
    pub connection_id: Option<String>,
    pub peer_service_id: Option<String>,
    pub peer_device_id: Option<String>,
    pub peer_hmd_name: Option<String>,
    pub ch0_seq: u32,
    pub named_switch_channels: Vec<(String, u8)>,
}

/// 通过独立握手预检后的合法入站 TCP 连接载体（尚未接管主状态机）。
#[derive(Debug)]
pub struct ProbedInboundTcp {
    pub stream: TcpStream,
    pub peer_addr: SocketAddr,
    pub prefetched_frames: Vec<MuxFrame>,
    pub leftover_buf: BytesMut,
    pub prc1_token: Option<[u8; 8]>,
    pub peer_service_id: Option<String>,
    pub peer_device_id: Option<String>,
    /// 独立预检任务内是否已通过 Ch1 `ApplyConnectPermissionRequest` 权限校验（受保护态下必须为真才允许抢占）。
    pub ch1_permission_verified: bool,
    /// 非空表示独立预检任务内已完成 Ch0 握手并已发送 `ResetConnectPermissionEvent`，移交后主状态机恢复至 `Ch1Idle` 并重放后续帧。
    pub pre_handshaked: Option<PreHandshakedInboundState>,
}

fn matches_guarded_peer_identity(
    guarded: &GuardedSessionInfo,
    peer_service_id: Option<&str>,
    peer_device_id: Option<&str>,
    prc1_token: Option<[u8; 8]>,
) -> bool {
    let sid_match = matches!(
        (peer_service_id, guarded.peer_service_id.as_deref()),
        (Some(a), Some(b)) if !a.is_empty() && a == b
    );
    let did_match = matches!(
        (peer_device_id, guarded.peer_device_id.as_deref()),
        (Some(a), Some(b)) if !a.is_empty() && a == b
    );
    let prc1_match = matches!(
        (prc1_token, guarded.last_prc1_token),
        (Some(a), Some(b)) if a == b
    );
    sid_match || did_match || prc1_match
}

async fn write_probe_chunk(stream: &mut TcpStream, bytes: &[u8]) -> Result<(), String> {
    stream
        .write_all(bytes)
        .await
        .map_err(|err| format!("TCP write error during inbound probe: {err}"))
}

async fn reply_probe_ch0_keepalive(
    stream: &mut TcpStream,
    host_service_id: &str,
    connection_id: &str,
    seq: u32,
) -> Result<(), String> {
    let resp = KeepAliveMessage {
        timestamp_ms: WallUnixMs::now().as_ms(),
        service_id: host_service_id.to_owned(),
        connection_id: connection_id.to_owned(),
        service_version: DEFAULT_SERVICE_VERSION.to_owned(),
    };
    let mux = build_keep_alive_response(seq, &resp)
        .encode_mux_frame()
        .map_err(|err| format!("failed to encode probe KeepAliveResponse: {err}"))?;
    write_probe_chunk(stream, &mux).await
}

async fn reply_probe_ch0_clock_sync(
    stream: &mut TcpStream,
    seq: u32,
    payload: &[u8],
) -> Result<(), String> {
    let req = ClockSyncRequest::decode(payload)
        .map_err(|err| format!("invalid ClockSyncRequest during probe: {err}"))?;
    let t2 = MonotonicNs::now_non_negative_us();
    let t3 = MonotonicNs::now_non_negative_us().max(t2);
    let resp = ClockSyncResponse {
        seq: req.seq,
        client_send_us: req.client_send_us,
        server_recv_us: t2,
        server_send_us: t3,
    };
    let mux = build_clock_sync_response(seq, &resp)
        .encode_mux_frame()
        .map_err(|err| format!("failed to encode probe ClockSyncResponse: {err}"))?;
    write_probe_chunk(stream, &mux).await
}

/// 在独立临时任务中预检新入站 TCP 连接：
/// - 放行并正常回复握手前到达的 Ch0 `CMD_KEEP_ALIVE` 与 `CMD_CLOCK_SYNC`（对齐真头显 `S01_r01` 先保活再握手的真实包序）；
/// - 拒绝任何端口扫描、空连、HTTP/SSH/乱码、非法前置通道或超时连接，绝不打断主状态机；
/// - 当主状态机处于受保护态（`Authorized` / `AwaitingWirelessConfirm` 且未静默超时）时，
///   在独立任务内完整跑完轻量 Ch0 握手直至读到 Ch1 `ApplyConnectPermissionRequest`：
///   - `SameAccount` `token` 不匹配：直接回 `ApplyConnectPermissionResponse(err=-1, state_type=current)` 并关闭；
///   - 合法但非同一台头显：直接回 `ApplyConnectPermissionResponse(ok, state_type=Connected/Connecting)`（若再发 `ConnectRequest` 回 `RESULT_CODE_INVALID_PEER_CONNECT_STATE`）并关闭，零触碰当前会话；
///   - 已通过 Ch1 鉴权且确认为同一台头显重连：保留已完成的 Ch0 状态并将 `ApplyConnectPermissionRequest` 作为预读帧移交主状态机接管。
pub async fn probe_inbound_tcp_handshake(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    ctx: InboundProbeContext,
    timeout: Duration,
) -> Result<ProbedInboundTcp, String> {
    const MAX_PROBE_BUF_BYTES: usize = 64 * 1024;
    let probe_fut = async {
        let mut buf = BytesMut::with_capacity(4096);
        let mut tmp = [0u8; 4096];
        let mut prefetched_frames = Vec::with_capacity(2);
        let mut prc1_token = None;
        let mut saw_prc1 = false;
        let mut peer_service_id: Option<String> = None;
        let mut peer_device_id: Option<String> = None;
        let mut peer_hmd_name: Option<String> = None;
        let mut connection_id: Option<String> = None;
        let mut ch0_seq: u32 = 0;
        let mut pending_alloc_seq: Option<u32> = None;
        let mut named_switch_channels: Vec<(String, u8)> = Vec::new();
        let mut pico_connect_channel: Option<u8> = None;
        let mut reset_perm_sent = false;
        let mut rejected_busy_after_perm = false;

        let is_guarded = ctx.guarded_session.is_some();

        loop {
            while let Some(frame) = try_decode_mux_frame(&mut buf)
                .map_err(|err| format!("invalid mux frame during inbound probe: {err}"))?
            {
                match frame.channel {
                    CHANNEL_PREAMBLE => {
                        if saw_prc1 {
                            return Err("duplicate PRC1 preamble during inbound probe".to_owned());
                        }
                        let prc1 = Prc1Preamble::decode_from_mux(&frame)
                            .map_err(|err| format!("invalid PRC1 preamble: {err}"))?;
                        saw_prc1 = true;
                        prc1_token = Some(prc1.token);
                        if !is_guarded {
                            prefetched_frames.push(frame);
                        }
                    }
                    CHANNEL_CH0 => {
                        let pkt = Ch0Packet::decode(&frame.payload)
                            .map_err(|err| format!("invalid Ch0 packet during probe: {err}"))?;
                        match pkt {
                            Ch0Packet::Request {
                                cmd: CMD_KEEP_ALIVE,
                                seq,
                                ..
                            } => {
                                reply_probe_ch0_keepalive(
                                    &mut stream,
                                    &ctx.host_service_id,
                                    connection_id.as_deref().unwrap_or(""),
                                    seq,
                                )
                                .await?;
                            }
                            Ch0Packet::Request {
                                cmd: CMD_CLOCK_SYNC,
                                seq,
                                payload,
                            } => {
                                reply_probe_ch0_clock_sync(&mut stream, seq, payload.as_ref())
                                    .await?;
                            }
                            Ch0Packet::Request {
                                cmd: CMD_CONNECT_PEER_SERVICE,
                                seq,
                                payload,
                            } => {
                                let req = ConnectPeerServiceRequest::decode(payload.as_ref())
                                    .map_err(|err| {
                                        format!("invalid ConnectPeerServiceRequest: {err}")
                                    })?;
                                let req_sid = req
                                    .service_info
                                    .as_ref()
                                    .map(|s| s.service_id.trim())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned);
                                let req_did = req
                                    .device_info
                                    .as_ref()
                                    .map(|d| d.device_id.trim())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned);
                                let req_name = req
                                    .device_info
                                    .as_ref()
                                    .map(|d| d.device_name.trim())
                                    .filter(|s| !s.is_empty())
                                    .map(friendly_headset_name);
                                if req_sid.is_some() {
                                    peer_service_id = req_sid;
                                }
                                if req_did.is_some() {
                                    peer_device_id = req_did;
                                }
                                if req_name.is_some() {
                                    peer_hmd_name = req_name;
                                }
                                connection_id = Some(req.connection_id.clone());

                                if !is_guarded {
                                    prefetched_frames.push(frame);
                                    return Ok(ProbedInboundTcp {
                                        stream,
                                        peer_addr,
                                        prefetched_frames,
                                        leftover_buf: buf,
                                        prc1_token,
                                        peer_service_id,
                                        peer_device_id,
                                        ch1_permission_verified: false,
                                        pre_handshaked: None,
                                    });
                                }

                                // 受保护态：在独立预检任务内完成轻量 Ch0 握手，待 Ch1 鉴权后再决定是否移交主状态机
                                let resp = ConnectPeerServiceResponse {
                                    result: Some(RpcResult::success()),
                                    device_info: Some(build_host_device_info(&ctx.host_service_id)),
                                    service_info: Some(build_host_service_info(
                                        &ctx.host_service_id,
                                    )),
                                    connection_id: req.connection_id,
                                    session_token: req.session_token,
                                };
                                let resp_mux = build_connect_peer_service_response(seq, &resp)
                                    .encode_mux_frame()
                                    .map_err(|err| {
                                        format!("failed to encode probe ConnectPeerServiceResponse: {err}")
                                    })?;
                                write_probe_chunk(&mut stream, &resp_mux).await?;

                                ch0_seq = ch0_seq.wrapping_add(1).max(1);
                                let alloc_seq = ch0_seq;
                                pending_alloc_seq = Some(alloc_seq);
                                let alloc_mux = build_allocate_switch_channel_request(
                                    alloc_seq,
                                    SWITCH_NAME_PICO_CONNECT,
                                    u32::from(CHANNEL_DEFAULT_PICO_CONNECT),
                                )
                                .encode_mux_frame()
                                .map_err(|err| {
                                    format!("failed to encode probe AllocateSwitchChannelRequest: {err}")
                                })?;
                                write_probe_chunk(&mut stream, &alloc_mux).await?;
                            }
                            Ch0Packet::Request {
                                cmd: CMD_PROCESS_SERVICE_REQUEST,
                                seq,
                                payload,
                            } => {
                                let alloc = decode_allocate_switch_channel(payload.as_ref())
                                    .map_err(|err| {
                                        format!("invalid AllocateSwitchChannel: {err}")
                                    })?;
                                if !is_guarded {
                                    prefetched_frames.push(frame);
                                    return Ok(ProbedInboundTcp {
                                        stream,
                                        peer_addr,
                                        prefetched_frames,
                                        leftover_buf: buf,
                                        prc1_token,
                                        peer_service_id,
                                        peer_device_id,
                                        ch1_permission_verified: false,
                                        pre_handshaked: None,
                                    });
                                }
                                if let Ok(ch_u8) = u8::try_from(alloc.channel_id) {
                                    if alloc.service_name == SWITCH_NAME_PICO_CONNECT {
                                        pico_connect_channel = Some(ch_u8);
                                    }
                                    if !named_switch_channels
                                        .iter()
                                        .any(|(n, c)| n == &alloc.service_name && *c == ch_u8)
                                    {
                                        named_switch_channels
                                            .push((alloc.service_name.clone(), ch_u8));
                                    }
                                }
                                let alloc_resp = build_allocate_switch_channel_response(seq)
                                    .encode_mux_frame()
                                    .map_err(|err| {
                                        format!("failed to encode probe AllocateSwitchChannelResponse: {err}")
                                    })?;
                                write_probe_chunk(&mut stream, &alloc_resp).await?;

                                if let Some(ch1) = pico_connect_channel
                                    && !reset_perm_sent
                                {
                                    let reset = Ch1EventEnvelope::PreAuth(
                                        PreAuthCh1Event::ResetConnectPermission(
                                            ResetConnectPermissionEvent {
                                                reason: Some(RpcResult::new(
                                                    RESULT_CODE_INIT_CONNECT_PERMISSION,
                                                    "Init Connect Permission",
                                                )),
                                                state_type: PicoConnectState::Idle.as_i32(),
                                            },
                                        ),
                                    );
                                    let reset_mux = encode_ch1_mux_frame(ch1, &reset)
                                        .map_err(|err| {
                                            format!("failed to encode probe ResetConnectPermission: {err}")
                                        })?;
                                    write_probe_chunk(&mut stream, &reset_mux).await?;
                                    reset_perm_sent = true;
                                }
                            }
                            Ch0Packet::Response {
                                seq, error_code, ..
                            } if is_guarded => {
                                if error_code == 0 && pending_alloc_seq == Some(seq) {
                                    pending_alloc_seq = None;
                                    if pico_connect_channel.is_none() {
                                        pico_connect_channel = Some(CHANNEL_DEFAULT_PICO_CONNECT);
                                    }
                                    if !named_switch_channels
                                        .iter()
                                        .any(|(n, _)| n == SWITCH_NAME_PICO_CONNECT)
                                    {
                                        named_switch_channels.push((
                                            SWITCH_NAME_PICO_CONNECT.to_owned(),
                                            CHANNEL_DEFAULT_PICO_CONNECT,
                                        ));
                                    }
                                    if let Some(ch1) = pico_connect_channel
                                        && !reset_perm_sent
                                    {
                                        let reset = Ch1EventEnvelope::PreAuth(
                                            PreAuthCh1Event::ResetConnectPermission(
                                                ResetConnectPermissionEvent {
                                                    reason: Some(RpcResult::new(
                                                        RESULT_CODE_INIT_CONNECT_PERMISSION,
                                                        "Init Connect Permission",
                                                    )),
                                                    state_type: PicoConnectState::Idle.as_i32(),
                                                },
                                            ),
                                        );
                                        let reset_mux = encode_ch1_mux_frame(ch1, &reset)
                                            .map_err(|err| {
                                                format!("failed to encode probe ResetConnectPermission: {err}")
                                            })?;
                                        write_probe_chunk(&mut stream, &reset_mux).await?;
                                        reset_perm_sent = true;
                                    }
                                }
                            }
                            Ch0Packet::Notify { .. } if is_guarded => {}
                            other => {
                                return Err(format!(
                                    "unexpected Ch0 packet before handshake: {other:?}"
                                ));
                            }
                        }
                    }
                    ch if is_guarded && pico_connect_channel == Some(ch) => {
                        let guarded = ctx
                            .guarded_session
                            .as_ref()
                            .expect("guarded_session present");
                        let envelope = decode_ch1_event(&frame.payload)
                            .map_err(|err| format!("invalid Ch1 packet during probe: {err}"))?;
                        match envelope {
                            Ch1EventEnvelope::PreAuth(
                                PreAuthCh1Event::ApplyConnectPermissionRequest(req),
                            ) => {
                                if let Some(ref d) = req.device_info {
                                    let did = d.device_id.trim();
                                    if !did.is_empty() {
                                        peer_device_id = Some(did.to_owned());
                                    }
                                    let dname = d.device_name.trim();
                                    if !dname.is_empty() {
                                        peer_hmd_name = Some(friendly_headset_name(dname));
                                    }
                                }
                                let permitted = match ctx.connect_policy.verification_mode {
                                    VerificationMode::Guest => true,
                                    VerificationMode::SameAccount => ctx
                                        .connect_policy
                                        .account_user_id
                                        .as_deref()
                                        .is_some_and(|uid| !uid.is_empty() && req.token == uid),
                                };
                                let full_cfg = encode_full_wire_config_for_mode(
                                    &ctx.streaming_settings,
                                    &ctx.connect_policy,
                                    &[],
                                    false,
                                )
                                .unwrap_or_default();

                                if !permitted {
                                    let resp = Ch1EventEnvelope::PreAuth(
                                        PreAuthCh1Event::ApplyConnectPermissionResponse(Box::new(
                                            ApplyConnectPermissionResponse {
                                                result: Some(RpcResult::new(
                                                    -1,
                                                    "Account verification failed",
                                                )),
                                                external_device_info: Some(build_host_device_info(
                                                    &ctx.host_service_id,
                                                )),
                                                connection_type: ConnectionType::Tcp.as_i32(),
                                                state_type: guarded.state_type,
                                                app_info: Some(build_host_app_info_with_gpu(
                                                    ctx.host_gpu_name.as_deref(),
                                                )),
                                                config_json_string: full_cfg,
                                            },
                                        )),
                                    );
                                    if let Ok(mux) = encode_ch1_mux_frame(ch, &resp) {
                                        let _ = stream.write_all(&mux).await;
                                        let _ = stream.flush().await;
                                    }
                                    return Err(
                                        "inbound SameAccount token verification failed while session guarded"
                                            .to_owned(),
                                    );
                                }

                                let same_device = matches_guarded_peer_identity(
                                    guarded,
                                    peer_service_id.as_deref(),
                                    peer_device_id.as_deref(),
                                    prc1_token,
                                );
                                if same_device {
                                    // 同一台已通过 Ch1 鉴权的头显重连：移交主状态机恢复 Ch0 并重放本帧触发接管与清理
                                    prefetched_frames.push(frame);
                                    return Ok(ProbedInboundTcp {
                                        stream,
                                        peer_addr,
                                        prefetched_frames,
                                        leftover_buf: buf,
                                        prc1_token,
                                        peer_service_id: peer_service_id.clone(),
                                        peer_device_id: peer_device_id.clone(),
                                        ch1_permission_verified: true,
                                        pre_handshaked: Some(PreHandshakedInboundState {
                                            connection_id,
                                            peer_service_id,
                                            peer_device_id,
                                            peer_hmd_name,
                                            ch0_seq,
                                            named_switch_channels,
                                        }),
                                    });
                                }

                                // 其他来访头显：如实回报 Connected / Connecting 状态，绝不触碰主状态机
                                let resp = Ch1EventEnvelope::PreAuth(
                                    PreAuthCh1Event::ApplyConnectPermissionResponse(Box::new(
                                        ApplyConnectPermissionResponse {
                                            result: Some(RpcResult::success()),
                                            external_device_info: Some(build_host_device_info(
                                                &ctx.host_service_id,
                                            )),
                                            connection_type: ConnectionType::Tcp.as_i32(),
                                            state_type: guarded.state_type,
                                            app_info: Some(build_host_app_info_with_gpu(
                                                ctx.host_gpu_name.as_deref(),
                                            )),
                                            config_json_string: full_cfg,
                                        },
                                    )),
                                );
                                let mux = encode_ch1_mux_frame(ch, &resp).map_err(|err| {
                                    format!(
                                        "failed to encode busy ApplyConnectPermissionResponse: {err}"
                                    )
                                })?;
                                write_probe_chunk(&mut stream, &mux).await?;
                                let _ = stream.flush().await;
                                rejected_busy_after_perm = true;
                            }
                            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(req))
                                if rejected_busy_after_perm =>
                            {
                                let busy_resp = Ch1EventEnvelope::PreAuth(
                                    PreAuthCh1Event::ConnectResponse(Box::new(
                                        ConnectToExternalDeviceResponse {
                                            result: Some(RpcResult::new(
                                                RESULT_CODE_INVALID_PEER_CONNECT_STATE,
                                                "Invalid Peer PICO Connect State",
                                            )),
                                            hmd_device_info: req.hmd_device_info,
                                            external_device_info: Some(build_host_device_info(
                                                &ctx.host_service_id,
                                            )),
                                            connection_type: ConnectionType::Tcp.as_i32(),
                                            state_type: guarded.state_type,
                                            config_json_str: String::new(),
                                        },
                                    )),
                                );
                                if let Ok(mux) = encode_ch1_mux_frame(ch, &busy_resp) {
                                    let _ = stream.write_all(&mux).await;
                                    let _ = stream.flush().await;
                                }
                                return Err(
                                    "rejected ConnectRequest from other peer while session is active/connecting"
                                        .to_owned(),
                                );
                            }
                            other => {
                                return Err(format!(
                                    "unexpected Ch1 event during guarded inbound probe: {other:?}"
                                ));
                            }
                        }
                    }
                    other => {
                        return Err(format!(
                            "unexpected channel 0x{other:02X} before Ch0 handshake"
                        ));
                    }
                }
            }

            if buf.len() >= MAX_PROBE_BUF_BYTES {
                return Err("inbound handshake probe buffer exceeded limit".to_owned());
            }
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|err| format!("TCP read error during inbound probe: {err}"))?;
            if n == 0 {
                return Err("TCP EOF before Ch0 handshake completed".to_owned());
            }
            buf.extend_from_slice(&tmp[..n]);
        }
    };

    tokio::time::timeout(timeout, probe_fut)
        .await
        .map_err(|_| format!("inbound handshake probe timed out after {timeout:?}"))?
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
                        Some(MediaOutboundItem::Single(chunk)) => {
                            if !write_all_or_report_closed(&mut writer, &writer_tx, conn_id, &chunk).await {
                                return;
                            }
                        }
                        Some(MediaOutboundItem::VideoSingle {
                            channel,
                            is_keyframe,
                            frame,
                        }) => {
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
                        Some(MediaOutboundItem::StereoPair {
                            left_channel,
                            right_channel,
                            is_keyframe,
                            left,
                            right,
                        }) => {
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
                        Some(MediaOutboundItem::ExitControlFrames(frames)) => {
                            for chunk in frames {
                                if !write_all_or_report_closed(&mut writer, &writer_tx, conn_id, &chunk).await {
                                    return;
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

fn configure_tcp_socket(stream: &TcpStream) {
    let sock_ref = SockRef::from(stream);
    if let Err(err) = sock_ref.set_tcp_nodelay(true) {
        tracing::warn!(%err, "failed to set TCP_NODELAY on session socket");
    }
    if let Err(err) = sock_ref.set_send_buffer_size(2 * 1024 * 1024) {
        tracing::warn!(%err, "failed to set SO_SNDBUF on session socket");
    }
    if let Err(err) = sock_ref.set_recv_buffer_size(2 * 1024 * 1024) {
        tracing::warn!(%err, "failed to set SO_RCVBUF on session socket");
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
        tracing::warn!(option = name, value, %err, "failed to set TCP keepalive socket option");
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
        tracing::debug!(option = name, value, %err, "failed to set optional TCP QoS socket option");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
    use tokio::net::TcpListener;

    fn get_sockopt_i32(fd: libc::c_int, level: libc::c_int, optname: libc::c_int) -> i32 {
        let mut val: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `fd` is a valid open socket; `val` and `len` are valid initialized out-params.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                level,
                optname,
                (&raw mut val).cast::<libc::c_void>(),
                &raw mut len,
            )
        };
        assert_eq!(
            rc,
            0,
            "getsockopt failed: {}",
            std::io::Error::last_os_error()
        );
        val
    }

    #[tokio::test]
    async fn configure_tcp_socket_enables_keepalive_and_user_timeout() {
        let listener = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let client_fut = TcpStream::connect(addr);
        let (server_res, client_res) = tokio::join!(listener.accept(), client_fut);
        let (_server, _) = server_res.unwrap();
        let client = client_res.unwrap();

        configure_tcp_socket(&client);
        let fd = client.as_raw_fd();
        assert_eq!(
            get_sockopt_i32(fd, libc::IPPROTO_IP, libc::IP_TOS),
            STREAMING_TCP_DSCP_AF41_TOS
        );
        assert_ne!(get_sockopt_i32(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE), 0);
        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                get_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_KEEPIDLE),
                DEFAULT_TCP_KEEPIDLE_SECS
            );
            assert_eq!(
                get_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL),
                DEFAULT_TCP_KEEPINTVL_SECS
            );
            assert_eq!(
                get_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_KEEPCNT),
                DEFAULT_TCP_KEEPCNT
            );
            assert_eq!(
                get_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT),
                DEFAULT_TCP_USER_TIMEOUT_MS
            );
        }
    }

    #[test]
    fn clock_sync_tracker_extreme_i64_min_max_timestamps_never_panic_or_pollute_window() {
        let mut tracker = ClockSyncTracker::new();
        let baseline_offset_us = 1_000_000u64; // +1.0s
        let expected_baseline_ns = 1_000_000_000i64;

        // 1) Establish a clean monotonic baseline (+1.0s offset, 2ms RTT).
        for seq in 1..=3 {
            let t1 = 10_000_000u64 + u64::from(seq) * 1_000_000;
            let t2 = t1 + baseline_offset_us + 1_000;
            let t3 = t2 + 200;
            let t4 = t1 + 2_200;
            tracker.record_outbound_with_seq_and_t1(seq, t1);
            let m = tracker
                .complete_inbound_at_t4(seq, t1, t2, t3, t4)
                .expect("baseline sample must complete");
            assert_eq!(m.aligned_offset_ns, expected_baseline_ns);
        }

        // 2) Corrupt sample whose NTP offset clamps to i64::MIN -> `i64::MIN.saturating_sub(cur_aligned)`
        //    would saturate to `i64::MIN` and panic on `.abs()` in debug builds (or wrap negative in release).
        let huge_t = u64::MAX / 2;
        tracker.record_outbound_with_seq_and_t1(4, huge_t);
        let min_spike = tracker
            .complete_inbound_at_t4(4, huge_t, 0, 0, huge_t)
            .expect("i64::MIN corrupt sample must complete without panic");
        assert_eq!(min_spike.ntp_offset_ns, i64::MIN);
        assert_eq!(
            min_spike.aligned_offset_ns, expected_baseline_ns,
            "single i64::MIN outlier must not re-anchor or pollute sliding window"
        );
        assert_eq!(tracker.aligned_offset_ns(), Some(expected_baseline_ns));

        // 3) Alternating corrupt sample clamping to i64::MAX followed by another i64::MIN exercises
        //    the `prev_off` step-jump consistency comparison with `i64::MIN` / `i64::MAX` difference.
        tracker.record_outbound_with_seq_and_t1(5, 0);
        let max_spike = tracker
            .complete_inbound_at_t4(5, 0, huge_t, huge_t, 0)
            .expect("i64::MAX corrupt sample must complete without panic");
        assert_eq!(max_spike.ntp_offset_ns, i64::MAX);
        assert_eq!(max_spike.aligned_offset_ns, expected_baseline_ns);

        tracker.record_outbound_with_seq_and_t1(6, huge_t);
        let min_spike_2 = tracker
            .complete_inbound_at_t4(6, huge_t, 0, 0, huge_t)
            .expect("second i64::MIN sample after i64::MAX prev_off must not panic");
        assert_eq!(min_spike_2.ntp_offset_ns, i64::MIN);
        assert_eq!(min_spike_2.aligned_offset_ns, expected_baseline_ns);

        // 4) Subsequent normal sample confirms the sliding window stayed completely unpolluted.
        let t1 = 20_000_000u64;
        let t2 = t1 + baseline_offset_us + 1_000;
        let t3 = t2 + 200;
        let t4 = t1 + 2_200;
        tracker.record_outbound_with_seq_and_t1(7, t1);
        let recovered = tracker
            .complete_inbound_at_t4(7, t1, t2, t3, t4)
            .expect("normal sample after corrupt spikes must complete");
        assert_eq!(recovered.aligned_offset_ns, expected_baseline_ns);
        assert_eq!(recovered.residual_offset_ns, 0);
        assert_eq!(tracker.aligned_offset_ns(), Some(expected_baseline_ns));

        // 5) Direct extreme-baseline test: starting from i64::MAX baseline and receiving i64::MIN.
        let mut extreme = ClockSyncTracker::new();
        extreme.record_outbound_with_seq_and_t1(1, 0);
        let first = extreme
            .complete_inbound_at_t4(1, 0, huge_t, huge_t, 0)
            .expect("first i64::MAX sample");
        assert_eq!(first.aligned_offset_ns, i64::MAX);
        extreme.record_outbound_with_seq_and_t1(2, huge_t);
        let second = extreme
            .complete_inbound_at_t4(2, huge_t, 0, 0, huge_t)
            .expect("i64::MIN against i64::MAX baseline must not panic");
        assert_eq!(second.aligned_offset_ns, i64::MAX);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn high_priority_control_clock_sync_preempts_queued_media_and_samples_pre_write_t1() {
        use pico_protocol::ch0::Ch0Packet;
        use pico_protocol::frame::encode_mux_frame_bytes;
        use prost::Message as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local listener");
        let addr = listener.local_addr().unwrap();
        let (client_res, accept_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let mut peer = client_res.unwrap();
        let (server_stream, peer_addr) = accept_res.unwrap();

        let conn_id = ConnId(42);
        let (inbound_tx, mut inbound_rx) = mpsc::channel::<TransportInboundEvent>(32);
        let transport = attach_tcp_stream(
            conn_id,
            server_stream,
            peer_addr,
            [0x33; 8],
            false,
            Duration::from_secs(60),
            inbound_tx,
        );
        let media_tx = transport.clone_media_sender().unwrap();

        // Queue a stereo pair + several media frames, AND a high-priority ClockSyncRequest.
        let left_frame = encode_mux_frame_bytes(5, &[0xAA; 128]).unwrap();
        let right_frame = encode_mux_frame_bytes(7, &[0xBB; 128]).unwrap();
        media_tx
            .try_send(MediaOutboundItem::StereoPair {
                left_channel: 5,
                right_channel: 7,
                is_keyframe: true,
                left: left_frame,
                right: right_frame,
            })
            .unwrap();
        for _ in 0..4 {
            let audio_frame = encode_mux_frame_bytes(3, &[0x11; 64]).unwrap();
            media_tx
                .try_send(MediaOutboundItem::Single(audio_frame))
                .unwrap();
        }

        let before_send_us = MonotonicNs::now_non_negative_us();
        assert!(transport.try_send_clock_sync_request(77));

        // Writer must emit ClockSyncSent with a pre-write t1 >= before_send_us
        let sent_ev = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(TransportInboundEvent::ClockSyncSent {
                    conn_id: cid,
                    seq,
                    t1_mono_us,
                    ..
                }) = inbound_rx.recv().await
                {
                    return (cid, seq, t1_mono_us);
                }
            }
        })
        .await
        .expect("must receive ClockSyncSent notification");
        let after_write_us = MonotonicNs::now_non_negative_us();
        assert_eq!(sent_ev.0, conn_id);
        assert_eq!(sent_ev.1, 77);
        assert!(
            sent_ev.2 >= before_send_us && sent_ev.2 <= after_write_us,
            "pre-write t1={} must lie within [{before_send_us}, {after_write_us}]",
            sent_ev.2
        );

        // Read back frames from peer: verify StereoPair (ch=5 followed immediately by ch=7) AND Ch0 ClockSyncRequest(seq=77, client_send_us == sent_ev.2)
        let mut rx_buf = BytesMut::new();
        let mut tmp = [0u8; 2048];
        let mut decoded_channels = Vec::new();
        let mut saw_wire_t1 = None;
        while decoded_channels.len() < 7 {
            let n = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut tmp))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0);
            rx_buf.extend_from_slice(&tmp[..n]);
            while let Some(mux) = try_decode_mux_frame(&mut rx_buf).unwrap() {
                decoded_channels.push(mux.channel);
                if mux.channel == 0
                    && let Ok(Ch0Packet::Request { seq, payload, .. }) =
                        Ch0Packet::decode(&mux.payload)
                    && seq == 77
                {
                    let req = ClockSyncRequest::decode(payload.as_ref()).unwrap();
                    saw_wire_t1 = Some(req.client_send_us);
                }
            }
        }
        assert_eq!(saw_wire_t1, Some(sent_ev.2));
        let left_pos = decoded_channels
            .iter()
            .position(|&c| c == 5)
            .expect("must receive left VR eye frame");
        assert_eq!(
            decoded_channels.get(left_pos + 1).copied(),
            Some(7),
            "StereoPair must write left (ch=5) and right (ch=7) atomically back-to-back; got {decoded_channels:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn connect_headset_tcp_with_timeout_rejects_zero_and_enforces_deadline() {
        let err_zero =
            connect_headset_tcp_with_timeout(SocketAddr::from(([127, 0, 0, 1], 1)), Duration::ZERO)
                .await
                .unwrap_err();
        assert_eq!(err_zero.kind(), std::io::ErrorKind::TimedOut);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (dial_res, accept_res) = tokio::join!(
            connect_headset_tcp_with_timeout(addr, Duration::from_secs(1)),
            listener.accept()
        );
        let stream = dial_res.expect("dial with valid timeout must connect");
        assert!(stream.nodelay().unwrap());
        let _ = accept_res.expect("listener must accept dial");
    }

    #[test]
    fn clock_sync_tracker_bursts_initial_samples_then_paces_at_10s_steady_interval() {
        let mut tracker = ClockSyncTracker::new();
        let t0 = Instant::now();
        assert!(tracker.should_send_outbound(t0));

        for seq in 1..=CLOCK_SYNC_INITIAL_BURST_SAMPLES as u32 {
            let sent = t0 + Duration::from_secs(u64::from(seq));
            assert!(
                tracker.should_send_outbound(sent),
                "initial burst sample {seq} should be permitted immediately"
            );
            tracker.record_outbound_with_seq_and_timestamps(seq, sent, 1_000_000 * u64::from(seq));
            let m = tracker
                .complete_inbound_at_t4(
                    seq,
                    1_000_000 * u64::from(seq),
                    1_000_000 * u64::from(seq) + 5_000,
                    1_000_000 * u64::from(seq) + 5_020,
                    1_000_000 * u64::from(seq) + 400,
                )
                .expect("sample must complete");
            assert_eq!(m.seq, seq);
        }

        // 第 3 次样本完成后进入稳态 10s 周期：第 3 次发送在 t0+3s，9.9s 后仍应跳过，满 10s 放行
        let third_sent = t0 + Duration::from_secs(CLOCK_SYNC_INITIAL_BURST_SAMPLES);
        assert!(!tracker.should_send_outbound(third_sent + Duration::from_millis(9_999)));
        assert!(tracker.should_send_outbound(third_sent + CLOCK_SYNC_STEADY_INTERVAL));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn writer_task_drops_queued_stale_delta_frames_while_awaiting_idr_without_dropping_audio_or_exit_frames()
     {
        use pico_protocol::frame::encode_mux_frame_bytes;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (peer_res, accept_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let mut peer = peer_res.unwrap();
        let (server_stream, peer_addr) = accept_res.unwrap();

        let (inbound_tx, _inbound_rx) = mpsc::channel::<TransportInboundEvent>(32);
        let transport = attach_tcp_stream(
            ConnId(99),
            server_stream,
            peer_addr,
            [0x44; 8],
            false,
            Duration::from_secs(60),
            inbound_tx,
        );
        let media_tx = transport.clone_media_sender().unwrap();
        let metrics = transport.clone_queue_metrics();

        // 在 writer_task 调度消费前（current_thread），预先标记桌面通道 5 与 VR 双目通道 6/7 进入 awaiting_idr，
        // 并一次性排入旧 P 帧、音频帧、新 IDR 帧与退出控制帧。
        transport.mark_video_channel_awaiting_idr(5);
        transport.mark_video_channel_awaiting_idr(6);
        transport.mark_video_channel_awaiting_idr(7);

        let desk_p = encode_mux_frame_bytes(5, b"desk-stale-p").unwrap();
        let audio_pkt = encode_mux_frame_bytes(3, b"audio-10ms").unwrap();
        let desk_idr = encode_mux_frame_bytes(5, b"desk-fresh-idr").unwrap();
        let desk_p_after = encode_mux_frame_bytes(5, b"desk-p-after-idr").unwrap();
        let vr_p_l = encode_mux_frame_bytes(6, b"vr-stale-p-l").unwrap();
        let vr_p_r = encode_mux_frame_bytes(7, b"vr-stale-p-r").unwrap();
        let vr_idr_l = encode_mux_frame_bytes(6, b"vr-fresh-idr-l").unwrap();
        let vr_idr_r = encode_mux_frame_bytes(7, b"vr-fresh-idr-r").unwrap();
        let exit_ctrl = encode_mux_frame_bytes(1, b"exit-ctrl").unwrap();

        for _ in 0..3 {
            media_tx
                .try_send(MediaOutboundItem::VideoSingle {
                    channel: 5,
                    is_keyframe: false,
                    frame: desk_p.clone(),
                })
                .unwrap();
        }
        media_tx
            .try_send(MediaOutboundItem::Single(audio_pkt))
            .unwrap();
        media_tx
            .try_send(MediaOutboundItem::VideoSingle {
                channel: 5,
                is_keyframe: true,
                frame: desk_idr,
            })
            .unwrap();
        media_tx
            .try_send(MediaOutboundItem::VideoSingle {
                channel: 5,
                is_keyframe: false,
                frame: desk_p_after,
            })
            .unwrap();
        for _ in 0..2 {
            media_tx
                .try_send(MediaOutboundItem::StereoPair {
                    left_channel: 6,
                    right_channel: 7,
                    is_keyframe: false,
                    left: vr_p_l.clone(),
                    right: vr_p_r.clone(),
                })
                .unwrap();
        }
        media_tx
            .try_send(MediaOutboundItem::StereoPair {
                left_channel: 6,
                right_channel: 7,
                is_keyframe: true,
                left: vr_idr_l,
                right: vr_idr_r,
            })
            .unwrap();
        media_tx
            .try_send(MediaOutboundItem::ExitControlFrames(vec![exit_ctrl]))
            .unwrap();

        let mut rx_buf = BytesMut::new();
        let mut tmp = [0u8; 2048];
        let mut received = Vec::<(u8, Vec<u8>)>::new();
        while received.len() < 6 {
            let n = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut tmp))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0);
            rx_buf.extend_from_slice(&tmp[..n]);
            while let Some(mux) = try_decode_mux_frame(&mut rx_buf).unwrap() {
                received.push((mux.channel, mux.payload.to_vec()));
            }
        }
        assert_eq!(
            received,
            vec![
                (3, b"audio-10ms".to_vec()),
                (5, b"desk-fresh-idr".to_vec()),
                (5, b"desk-p-after-idr".to_vec()),
                (6, b"vr-fresh-idr-l".to_vec()),
                (7, b"vr-fresh-idr-r".to_vec()),
                (1, b"exit-ctrl".to_vec()),
            ]
        );
        assert_eq!(metrics.dropped_stale_delta_frames(), 5);
        assert!(!metrics.is_channel_awaiting_idr(5));
        assert!(!metrics.is_channel_awaiting_idr(6));
        assert!(!metrics.is_channel_awaiting_idr(7));
    }
}
