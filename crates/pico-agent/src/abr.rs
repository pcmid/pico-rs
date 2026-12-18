//! 弱网自适应码率（ABR）纯逻辑控制器。
//!
//! 综合消费三类链路信号：
//! 1. `"PUPB"` 单播探针实测 RTT（动态基线跟踪、RTT 抬升与抖动）；
//! 2. 近期滑动窗口增量丢包率（避免会话早期偶发丢包永久拖累）；
//! 3. 发送通道队列背压（积压深度比例、排队等待时长与满队列丢帧增量）。
//!
//! 全部状态迁移均由调用方显式传入单调毫秒时间 `now_ms`，零系统时钟/网络/I/O 依赖，
//! 便于在离线与双工具链环境下做确定性单元与集成验证。

/// 默认桌面 ABR 最低保护下限（kbps）。
pub const DEFAULT_DESKTOP_ABR_FLOOR_KBPS: u32 = 4_000;
/// 默认 VR 双目总码率 ABR 最低保护下限（kbps）。
pub const DEFAULT_VR_ABR_FLOOR_KBPS: u32 = 8_000;
/// 绝对安全下限（kbps），防止极端低上限场景跌穿编码器最小值。
pub const MIN_ABR_BITRATE_KBPS: u32 = 1_000;

/// ABR 控制器可配置阈值与节奏参数。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AbrConfig {
    /// 绝对最低码率下限（kbps）；实际生效下限为 `max(min_floor_kbps, ceiling * floor_ratio).min(ceiling)`。
    pub min_floor_kbps: u32,
    /// 相对用户/协商上限的最低比例下限（例如 `0.20` 表示保底 20% 上限）。
    pub floor_ratio_of_ceiling: f32,
    /// 窗口丢包率轻度拥塞阈值（`0.0..=1.0`，默认 `1.5%`）。
    pub loss_mild_threshold: f32,
    /// 窗口丢包率重度拥塞阈值（`0.0..=1.0`，默认 `5.0%`）。
    pub loss_severe_threshold: f32,
    /// 相对基线 RTT 的轻度抬升阈值（微秒，默认 `+15 ms`）。
    pub rtt_inflate_mild_us: u64,
    /// 相对基线 RTT 的重度抬升阈值（微秒，默认 `+40 ms`）。
    pub rtt_inflate_severe_us: u64,
    /// 绝对高 RTT 阈值（微秒，默认 `80 ms`）。
    pub rtt_abs_severe_us: u64,
    /// 平滑 RTT 抖动轻度阈值（微秒，默认 `12 ms`）。
    pub rtt_jitter_mild_us: u64,
    /// 发送队列积压深度比例轻度阈值（默认 `35%`）。
    pub queue_depth_mild_ratio: f32,
    /// 发送队列积压深度比例重度阈值（默认 `70%`）。
    pub queue_depth_severe_ratio: f32,
    /// 发送队列排队等待轻度阈值（毫秒，默认 `10 ms`）。
    pub queue_wait_mild_ms: u32,
    /// 发送队列排队等待重度阈值（毫秒，默认 `30 ms`）。
    pub queue_wait_severe_ms: u32,
    /// 轻度拥塞乘性降码率系数（默认 `0.85`，即 `-15%`）。
    pub mild_decrease_factor: f32,
    /// 重度拥塞乘性降码率系数（默认 `0.70`，即 `-30%`）。
    pub severe_decrease_factor: f32,
    /// 连续降码率冷却防抖窗口（毫秒，默认 `1,000 ms`）。
    pub decrease_cooldown_ms: u64,
    /// 链路恢复干净后开始上探回升前的稳定观察期（毫秒，默认 `3,000 ms`）。
    pub recovery_hold_ms: u64,
    /// 两次渐进上探恢复之间的最小步进间隔（毫秒，默认 `1,500 ms`）。
    pub recovery_step_interval_ms: u64,
    /// 单次渐进回升步长占上限比例（默认 `8%`，且至少 `+1,000 kbps`）。
    pub recovery_step_ratio: f32,
}

impl Default for AbrConfig {
    fn default() -> Self {
        Self::for_vr()
    }
}

impl AbrConfig {
    pub const fn for_vr() -> Self {
        Self {
            min_floor_kbps: DEFAULT_VR_ABR_FLOOR_KBPS,
            floor_ratio_of_ceiling: 0.20,
            loss_mild_threshold: 0.015,
            loss_severe_threshold: 0.05,
            rtt_inflate_mild_us: 15_000,
            rtt_inflate_severe_us: 40_000,
            rtt_abs_severe_us: 80_000,
            rtt_jitter_mild_us: 12_000,
            queue_depth_mild_ratio: 0.35,
            queue_depth_severe_ratio: 0.70,
            queue_wait_mild_ms: 10,
            queue_wait_severe_ms: 30,
            mild_decrease_factor: 0.85,
            severe_decrease_factor: 0.70,
            decrease_cooldown_ms: 1_000,
            recovery_hold_ms: 3_000,
            recovery_step_interval_ms: 1_500,
            recovery_step_ratio: 0.08,
        }
    }

    pub const fn for_desktop() -> Self {
        Self {
            min_floor_kbps: DEFAULT_DESKTOP_ABR_FLOOR_KBPS,
            ..Self::for_vr()
        }
    }

    pub fn effective_floor_kbps(&self, ceiling_kbps: u32) -> u32 {
        let ceiling = ceiling_kbps.max(MIN_ABR_BITRATE_KBPS);
        let ratio_floor =
            ((ceiling as f32) * self.floor_ratio_of_ceiling.clamp(0.05, 0.90)).round() as u32;
        self.min_floor_kbps
            .max(ratio_floor)
            .max(MIN_ABR_BITRATE_KBPS)
            .min(ceiling)
    }
}

/// 单次 ABR 评估周期采样的链路与队列状态。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AbrSignalSample {
    /// 单调递增时间戳（毫秒）。
    pub now_ms: u64,
    /// `"PUPB"` 单播探针本次实测 RTT（微秒；`None` 或 `Some(0)` 表示本周期无新 RTT 样本）。
    pub rtt_us: Option<u64>,
    /// 近期滑动窗口下行丢包率（`0.0..=1.0`）。
    pub window_loss_ratio: f32,
    /// 当前出站发送队列积压帧数。
    pub queue_depth: usize,
    /// 出站发送队列最大容量。
    pub queue_capacity: usize,
    /// 本采样周期内因发送队列满被丢弃的视频/媒体帧增量。
    pub queue_dropped_delta: u64,
    /// 本采样周期内发送队列出现的最大排队等待耗时（毫秒）。
    pub queue_wait_ms: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbrReason {
    Disabled,
    SteadyAtCeiling,
    DecreasedLoss,
    DecreasedRtt,
    DecreasedBackpressure,
    DecreasedCombined,
    CooldownHold,
    HoldingClean,
    Recovering,
    CeilingClamped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbrDecision {
    pub target_bitrate_kbps: u32,
    pub ceiling_bitrate_kbps: u32,
    pub floor_bitrate_kbps: u32,
    /// ABR 是否开启且当前处于主动降码率调节态（`target < ceiling`）。
    pub active: bool,
    /// 本次评估是否导致 `target_bitrate_kbps` 发生变化（需触发编码器在线改码率）。
    pub changed: bool,
    pub reason: AbrReason,
    pub baseline_rtt_us: Option<u64>,
    pub rtt_jitter_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CongestionSeverity {
    Clean,
    Mild,
    Severe,
}

#[derive(Clone, Debug)]
pub struct AbrController {
    config: AbrConfig,
    enabled: bool,
    ceiling_kbps: u32,
    floor_kbps: u32,
    target_kbps: u32,
    baseline_rtt_us: Option<u64>,
    last_rtt_us: Option<u64>,
    rtt_jitter_us: u64,
    last_decrease_ms: Option<u64>,
    clean_since_ms: Option<u64>,
    last_recovery_ms: Option<u64>,
}

impl Default for AbrController {
    fn default() -> Self {
        Self::new(true, 60_000, AbrConfig::for_vr())
    }
}

impl AbrController {
    pub fn new(enabled: bool, ceiling_kbps: u32, config: AbrConfig) -> Self {
        let ceiling = ceiling_kbps.max(MIN_ABR_BITRATE_KBPS);
        let floor = config.effective_floor_kbps(ceiling);
        Self {
            config,
            enabled,
            ceiling_kbps: ceiling,
            floor_kbps: floor,
            target_kbps: ceiling,
            baseline_rtt_us: None,
            last_rtt_us: None,
            rtt_jitter_us: 0,
            last_decrease_ms: None,
            clean_since_ms: None,
            last_recovery_ms: None,
        }
    }

    /// 会话起流或桌面↔VR 切换时重置控制器配置、上下限与链路基线。
    pub fn configure(&mut self, enabled: bool, ceiling_kbps: u32, config: AbrConfig) {
        let ceiling = ceiling_kbps.max(MIN_ABR_BITRATE_KBPS);
        self.config = config;
        self.enabled = enabled;
        self.ceiling_kbps = ceiling;
        self.floor_kbps = config.effective_floor_kbps(ceiling);
        self.target_kbps = ceiling;
        self.baseline_rtt_us = None;
        self.last_rtt_us = None;
        self.rtt_jitter_us = 0;
        self.last_decrease_ms = None;
        self.clean_since_ms = None;
        self.last_recovery_ms = None;
    }

    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 当「自动码率」开启且当前目标码率低于用户上限时视为处于活跃调节态（`autoRatePanel.active`）。
    pub const fn is_active(&self) -> bool {
        self.enabled && self.target_kbps < self.ceiling_kbps
    }

    pub const fn target_kbps(&self) -> u32 {
        self.target_kbps
    }

    pub const fn ceiling_kbps(&self) -> u32 {
        self.ceiling_kbps
    }

    pub const fn floor_kbps(&self) -> u32 {
        self.floor_kbps
    }

    pub const fn baseline_rtt_us(&self) -> Option<u64> {
        self.baseline_rtt_us
    }

    pub const fn rtt_jitter_us(&self) -> u64 {
        self.rtt_jitter_us
    }

    /// 动态开关「自动码率」：关闭时立即停用降码率并恢复为用户设定的上限码率。
    pub fn set_enabled(&mut self, enabled: bool) -> AbrDecision {
        let prev_target = self.target_kbps;
        self.enabled = enabled;
        if !enabled {
            self.target_kbps = self.ceiling_kbps;
            self.last_decrease_ms = None;
            self.clean_since_ms = None;
            self.last_recovery_ms = None;
            return self.make_decision(prev_target != self.target_kbps, AbrReason::Disabled);
        }
        self.target_kbps = self.target_kbps.clamp(self.floor_kbps, self.ceiling_kbps);
        self.make_decision(
            prev_target != self.target_kbps,
            if self.is_active() {
                AbrReason::HoldingClean
            } else {
                AbrReason::SteadyAtCeiling
            },
        )
    }

    /// 串流中途用户调高或调低码率上限时动态刷新 ceiling：
    /// - 关闭 ABR 或当前未处于限速态时，目标码率立即跟随新上限；
    /// - 处于限速态且新上限低于当前目标时立即钳制至新上限；
    /// - 处于限速态且新上限高于当前目标时，允许后续链路稳定后继续上探至新上限。
    pub fn set_ceiling_kbps(&mut self, new_ceiling_kbps: u32) -> AbrDecision {
        let prev_target = self.target_kbps;
        let was_throttled = self.is_active();
        let ceiling = new_ceiling_kbps.max(MIN_ABR_BITRATE_KBPS);
        self.ceiling_kbps = ceiling;
        self.floor_kbps = self.config.effective_floor_kbps(ceiling);

        if !self.enabled || !was_throttled || self.target_kbps > self.ceiling_kbps {
            self.target_kbps = self.ceiling_kbps;
        } else if self.target_kbps < self.floor_kbps {
            self.target_kbps = self.floor_kbps;
        }

        let reason = if !self.enabled {
            AbrReason::Disabled
        } else if self.target_kbps < prev_target {
            AbrReason::CeilingClamped
        } else if self.is_active() {
            AbrReason::HoldingClean
        } else {
            AbrReason::SteadyAtCeiling
        };
        self.make_decision(prev_target != self.target_kbps, reason)
    }

    /// 消费一次链路与队列采样，输出最新目标码率决策。
    pub fn evaluate(&mut self, sample: AbrSignalSample) -> AbrDecision {
        let prev_target = self.target_kbps;

        if !self.enabled {
            self.target_kbps = self.ceiling_kbps;
            return self.make_decision(prev_target != self.target_kbps, AbrReason::Disabled);
        }

        let rtt_sample = sample.rtt_us.filter(|&v| v > 0);
        if let Some(rtt) = rtt_sample {
            if let Some(prev_rtt) = self.last_rtt_us {
                let diff = rtt.abs_diff(prev_rtt);
                self.rtt_jitter_us = (self.rtt_jitter_us.saturating_mul(3) + diff) / 4;
            }
            self.last_rtt_us = Some(rtt);
        }

        let loss = if sample.window_loss_ratio.is_finite() {
            sample.window_loss_ratio.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let loss_sev = if loss >= self.config.loss_severe_threshold {
            CongestionSeverity::Severe
        } else if loss >= self.config.loss_mild_threshold {
            CongestionSeverity::Mild
        } else {
            CongestionSeverity::Clean
        };

        let rtt_sev = match rtt_sample {
            Some(rtt) => {
                let inflate = self
                    .baseline_rtt_us
                    .map_or(0, |base| rtt.saturating_sub(base));
                let jitter_congested = self.rtt_jitter_us >= self.config.rtt_jitter_mild_us
                    && inflate >= self.config.rtt_inflate_mild_us / 2;
                if inflate >= self.config.rtt_inflate_severe_us
                    || rtt >= self.config.rtt_abs_severe_us
                {
                    CongestionSeverity::Severe
                } else if inflate >= self.config.rtt_inflate_mild_us || jitter_congested {
                    CongestionSeverity::Mild
                } else {
                    CongestionSeverity::Clean
                }
            }
            None => CongestionSeverity::Clean,
        };

        let queue_ratio = if sample.queue_capacity > 0 {
            (sample.queue_depth as f32 / sample.queue_capacity as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let queue_sev = if sample.queue_dropped_delta > 0
            || queue_ratio >= self.config.queue_depth_severe_ratio
            || sample.queue_wait_ms >= self.config.queue_wait_severe_ms
        {
            CongestionSeverity::Severe
        } else if queue_ratio >= self.config.queue_depth_mild_ratio
            || sample.queue_wait_ms >= self.config.queue_wait_mild_ms
        {
            CongestionSeverity::Mild
        } else {
            CongestionSeverity::Clean
        };

        let triggered_dims = u8::from(loss_sev != CongestionSeverity::Clean)
            + u8::from(rtt_sev != CongestionSeverity::Clean)
            + u8::from(queue_sev != CongestionSeverity::Clean);

        let overall_sev = if loss_sev == CongestionSeverity::Severe
            || rtt_sev == CongestionSeverity::Severe
            || queue_sev == CongestionSeverity::Severe
            || triggered_dims >= 2
        {
            CongestionSeverity::Severe
        } else if triggered_dims == 1 {
            CongestionSeverity::Mild
        } else {
            CongestionSeverity::Clean
        };

        // 基线 RTT 更新：仅在链路无拥塞或观测到更低 RTT 时更新，避免拥塞尖峰污染基线。
        if let Some(rtt) = rtt_sample {
            match self.baseline_rtt_us {
                None => self.baseline_rtt_us = Some(rtt),
                Some(base) if rtt < base => {
                    self.baseline_rtt_us = Some((base.saturating_mul(3) + rtt) / 4);
                }
                Some(base) if overall_sev == CongestionSeverity::Clean => {
                    self.baseline_rtt_us = Some((base.saturating_mul(49) + rtt) / 50);
                }
                Some(_) => {}
            }
        }

        if overall_sev != CongestionSeverity::Clean {
            self.clean_since_ms = None;
            self.last_recovery_ms = None;

            if let Some(last_dec) = self.last_decrease_ms
                && sample.now_ms.saturating_sub(last_dec) < self.config.decrease_cooldown_ms
            {
                return self.make_decision(false, AbrReason::CooldownHold);
            }

            let factor = match overall_sev {
                CongestionSeverity::Severe => self.config.severe_decrease_factor,
                CongestionSeverity::Mild => self.config.mild_decrease_factor,
                CongestionSeverity::Clean => 1.0,
            };
            let next = ((self.target_kbps as f32) * factor).round() as u32;
            self.target_kbps = next.clamp(self.floor_kbps, self.ceiling_kbps);
            self.last_decrease_ms = Some(sample.now_ms);

            let reason = if triggered_dims >= 2 {
                AbrReason::DecreasedCombined
            } else if loss_sev != CongestionSeverity::Clean {
                AbrReason::DecreasedLoss
            } else if rtt_sev != CongestionSeverity::Clean {
                AbrReason::DecreasedRtt
            } else {
                AbrReason::DecreasedBackpressure
            };
            return self.make_decision(prev_target != self.target_kbps, reason);
        }

        // 链路干净：若已在用户上限则维持稳态；若低于上限则经过稳定观察期后渐进上探恢复。
        if self.target_kbps >= self.ceiling_kbps {
            self.target_kbps = self.ceiling_kbps;
            self.clean_since_ms = None;
            self.last_recovery_ms = None;
            return self.make_decision(prev_target != self.target_kbps, AbrReason::SteadyAtCeiling);
        }

        let clean_since = *self.clean_since_ms.get_or_insert(sample.now_ms);
        if sample.now_ms.saturating_sub(clean_since) < self.config.recovery_hold_ms {
            return self.make_decision(false, AbrReason::HoldingClean);
        }

        let can_step = self.last_recovery_ms.is_none_or(|last_rec| {
            sample.now_ms.saturating_sub(last_rec) >= self.config.recovery_step_interval_ms
        });
        if !can_step {
            return self.make_decision(false, AbrReason::HoldingClean);
        }

        let step = (((self.ceiling_kbps as f32) * self.config.recovery_step_ratio).round() as u32)
            .max(MIN_ABR_BITRATE_KBPS);
        self.target_kbps = self.target_kbps.saturating_add(step).min(self.ceiling_kbps);
        self.last_recovery_ms = Some(sample.now_ms);
        self.make_decision(prev_target != self.target_kbps, AbrReason::Recovering)
    }

    const fn make_decision(&self, changed: bool, reason: AbrReason) -> AbrDecision {
        AbrDecision {
            target_bitrate_kbps: self.target_kbps,
            ceiling_bitrate_kbps: self.ceiling_kbps,
            floor_bitrate_kbps: self.floor_kbps,
            active: self.is_active(),
            changed,
            reason,
            baseline_rtt_us: self.baseline_rtt_us,
            rtt_jitter_us: self.rtt_jitter_us,
        }
    }
}
