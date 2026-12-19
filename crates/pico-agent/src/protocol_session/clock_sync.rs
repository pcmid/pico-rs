use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use pico_ipc::time::MonotonicNs;
use pico_protocol::ch0::compute_ntp_offset_ns;

use super::{CLOCK_SYNC_INITIAL_BURST_SAMPLES, CLOCK_SYNC_STEADY_INTERVAL};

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

    pub(super) fn record_outbound_with_seq_and_timestamps(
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
