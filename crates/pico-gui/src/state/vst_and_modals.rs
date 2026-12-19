use pico_ipc::control::{
    ActiveStreamingMode, ChromaHistoryColor, ConnectionStateView, DaemonStateView,
    OpenXrRuntimeActivationView, StreamingTelemetryView, TrackingTelemetryView, VrResolutionPreset,
    VstChromaKey,
};
use pico_ipc::time::MonotonicNs;

use super::agent_control::{ActiveHeadsetRisk, StopAgentRiskInfo, stop_agent_risk_summary};
use super::{TOAST_DURATION_MS, ULTRA_BITRATE_COUNTDOWN_SECS};
use crate::ipc_client::{LinkTelemetrySample, StreamingTelemetrySample, TrackingTelemetrySample};

// =============================================================================
// VST 环境透视模式 360×520 拾色器弹窗状态机（含快照回滚与队首历史色更新）
// =============================================================================

/// 7 个原生快捷色块（绿幕绿、蓝幕蓝、青、品红、黄、白、黑）。
pub const VST_PRESET_COLORS: [[f64; 3]; 7] = [
    [0.0, 1.0, 0.0],
    [0.0, 0.48, 1.0],
    [0.0, 0.85, 0.85],
    [1.0, 0.0, 1.0],
    [1.0, 0.84, 0.0],
    [1.0, 1.0, 1.0],
    [0.0, 0.0, 0.0],
];

pub fn rgb_unit_to_hsv(rgb: [f64; 3]) -> (f32, f32, f32) {
    let r = rgb[0].clamp(0.0, 1.0) as f32;
    let g = rgb[1].clamp(0.0, 1.0) as f32;
    let b = rgb[2].clamp(0.0, 1.0) as f32;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let h = if delta < 1e-6 {
        0.0
    } else if (max - r).abs() < 1e-6 {
        60.0 * (((g - b) / delta).rem_euclid(6.0))
    } else if (max - g).abs() < 1e-6 {
        60.0 * (((b - r) / delta) + 2.0)
    } else {
        60.0 * (((r - g) / delta) + 4.0)
    };
    let s = if max < 1e-6 { 0.0 } else { delta / max };
    (h.clamp(0.0, 359.9), s.clamp(0.0, 1.0), max.clamp(0.0, 1.0))
}

pub fn hsv_to_rgb_unit(h_deg: f32, s: f32, v: f32) -> [f64; 3] {
    let h = h_deg.rem_euclid(360.0);
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let c = v * s;
    let x = c * (1.0 - (((h / 60.0) % 2.0) - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    let round4 = |val: f32| (f64::from((val + m).clamp(0.0, 1.0)) * 10_000.0).round() / 10_000.0;
    [round4(r1), round4(g1), round4(b1)]
}

pub fn tolerance_pct_to_similarity(pct: f64) -> f64 {
    let v = (pct.clamp(0.0, 100.0) / 100.0) * 0.6;
    (v * 10_000.0).round() / 10_000.0
}

pub fn similarity_to_tolerance_pct(sim: f64) -> f64 {
    ((sim / 0.6) * 100.0).clamp(0.0, 100.0).round()
}

pub fn smooth_pct_to_smoothness(pct: f64) -> f64 {
    let v = 0.0001 + (pct.clamp(0.0, 100.0) / 100.0) * (0.3 - 0.0001);
    (v * 10_000.0).round() / 10_000.0
}

pub fn smoothness_to_smooth_pct(smoothness: f64) -> f64 {
    (((smoothness - 0.0001) / (0.3 - 0.0001)) * 100.0)
        .clamp(0.0, 100.0)
        .round()
}

fn color_approx_eq(a: &[f64; 3], b: &[f64; 3]) -> bool {
    (a[0] - b[0]).abs() < 0.005 && (a[1] - b[1]).abs() < 0.005 && (a[2] - b[2]).abs() < 0.005
}

/// 360×520 VST 拾色器弹窗会话状态（打开时保存完整快照，取消 100% 回滚，确认压入 `history_colors` 队首）。
#[derive(Clone, Debug, PartialEq)]
pub struct VstColorPickerSession {
    pub snapshot_before_open: Option<VstChromaKey>,
    pub initial_color: [f64; 3],
    pub initial_transparency: f64,
    pub draft: VstChromaKey,
    pub hue_deg: f32,
    pub sat: f32,
    pub val: f32,
}

impl VstColorPickerSession {
    pub fn open(current: Option<&VstChromaKey>) -> Self {
        let draft = current.cloned().unwrap_or_else(|| VstChromaKey {
            enabled: true,
            ..VstChromaKey::default()
        });
        let (hue_deg, sat, val) = rgb_unit_to_hsv(draft.key_color);
        Self {
            snapshot_before_open: current.cloned(),
            initial_color: draft.key_color,
            initial_transparency: draft.transparency,
            draft,
            hue_deg,
            sat,
            val,
        }
    }

    pub fn set_sv(&mut self, sat: f32, val: f32) {
        self.sat = sat.clamp(0.0, 1.0);
        self.val = val.clamp(0.0, 1.0);
        self.draft.key_color = hsv_to_rgb_unit(self.hue_deg, self.sat, self.val);
    }

    pub fn set_hue(&mut self, hue_deg: f32) {
        self.hue_deg = hue_deg.clamp(0.0, 359.0);
        self.draft.key_color = hsv_to_rgb_unit(self.hue_deg, self.sat, self.val);
    }

    pub fn set_transparency_pct(&mut self, pct: f64) {
        let t = (pct.clamp(0.0, 100.0) / 100.0 * 100.0).round() / 100.0;
        self.draft.transparency = t;
    }

    pub fn set_rgb_u8(&mut self, r: u8, g: u8, b: u8) {
        let rgb = [
            (f64::from(r) / 255.0 * 10_000.0).round() / 10_000.0,
            (f64::from(g) / 255.0 * 10_000.0).round() / 10_000.0,
            (f64::from(b) / 255.0 * 10_000.0).round() / 10_000.0,
        ];
        self.draft.key_color = rgb;
        let (h, s, v) = rgb_unit_to_hsv(rgb);
        self.hue_deg = h;
        self.sat = s;
        self.val = v;
    }

    pub fn rgb_u8(&self) -> (u8, u8, u8) {
        (
            (self.draft.key_color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.draft.key_color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.draft.key_color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        )
    }

    pub fn transparency_pct(&self) -> u8 {
        (self.draft.transparency.clamp(0.0, 1.0) * 100.0).round() as u8
    }

    pub fn set_tolerance_pct(&mut self, pct: f64) {
        self.draft.similarity = tolerance_pct_to_similarity(pct);
    }

    pub fn tolerance_pct(&self) -> f64 {
        similarity_to_tolerance_pct(self.draft.similarity)
    }

    pub fn set_smooth_pct(&mut self, pct: f64) {
        self.draft.smoothness = smooth_pct_to_smoothness(pct);
    }

    pub fn smooth_pct(&self) -> f64 {
        smoothness_to_smooth_pct(self.draft.smoothness)
    }

    pub fn select_swatch(&mut self, key_color: [f64; 3], transparency: f64) {
        self.draft.key_color = key_color;
        self.draft.transparency = transparency.clamp(0.0, 1.0);
        let (h, s, v) = rgb_unit_to_hsv(key_color);
        self.hue_deg = h;
        self.sat = s;
        self.val = v;
    }

    /// 合并历史色与预设色（最多 10 个色块，去重展示）。
    pub fn combined_swatches(&self) -> Vec<ChromaHistoryColor> {
        let mut out: Vec<ChromaHistoryColor> = Vec::with_capacity(10);
        for item in &self.draft.history_colors {
            if out.len() >= 10 {
                break;
            }
            if !out.iter().any(|existing| {
                color_approx_eq(&existing.key_color, &item.key_color)
                    && (existing.transparency - item.transparency).abs() < 0.02
            }) {
                out.push(item.clone());
            }
        }
        for preset in VST_PRESET_COLORS {
            if out.len() >= 10 {
                break;
            }
            if !out
                .iter()
                .any(|existing| color_approx_eq(&existing.key_color, &preset))
            {
                out.push(ChromaHistoryColor {
                    key_color: preset,
                    transparency: 1.0,
                });
            }
        }
        out
    }

    /// 确认提交：将当前色压入 `history_colors` 队首（去重并截断至 10 条），通过 `VstChromaKey::validate()` 校验后返回。
    pub fn confirm_commit(&self) -> Result<VstChromaKey, String> {
        let mut committed = self.draft.clone();
        committed.enabled = true;
        let current_entry = ChromaHistoryColor {
            key_color: committed.key_color,
            transparency: committed.transparency,
        };
        committed.history_colors.retain(|item| {
            !(color_approx_eq(&item.key_color, &current_entry.key_color)
                && (item.transparency - current_entry.transparency).abs() < 0.02)
        });
        committed.history_colors.insert(0, current_entry);
        committed.history_colors.truncate(10);
        committed.validate().map_err(|e| e.to_string())?;
        Ok(committed)
    }

    /// 取消编辑：完整回滚到打开拾色器前的快照。
    pub fn cancel_rollback(&self) -> Option<VstChromaKey> {
        self.snapshot_before_open.clone()
    }
}

/// 从 `VstChromaKey` 生成行内 7 个快捷色块（优先历史色，补足内置预设色）。
pub fn vst_inline_quick_swatches(chroma: Option<&VstChromaKey>) -> Vec<ChromaHistoryColor> {
    let mut out = Vec::with_capacity(7);
    if let Some(c) = chroma {
        for item in &c.history_colors {
            if out.len() >= 7 {
                break;
            }
            if !out
                .iter()
                .any(|e: &ChromaHistoryColor| color_approx_eq(&e.key_color, &item.key_color))
            {
                out.push(item.clone());
            }
        }
    }
    for preset in VST_PRESET_COLORS {
        if out.len() >= 7 {
            break;
        }
        if !out
            .iter()
            .any(|e: &ChromaHistoryColor| color_approx_eq(&e.key_color, &preset))
        {
            out.push(ChromaHistoryColor {
                key_color: preset,
                transparency: 1.0,
            });
        }
    }
    out
}

// =============================================================================
// 统一模态弹窗、窗口关闭策略与底部 4 秒 Toast 状态机
// =============================================================================

/// 统一界面模态弹窗状态机（除最高优先级的无线 30s 确认窗外，其余弹窗由本状态机独占管理，严禁弹窗套弹窗）。
#[derive(Clone, Debug, Default, PartialEq)]
pub enum UiModalState {
    #[default]
    None,
    /// 首次关闭窗口未设置托盘策略时的询问窗。
    CloseTrayAsk,
    /// 彻底退出时检测到活跃头显或 OpenXR/串流会话的二次确认窗。
    StreamingQuitConfirm(StopAgentRiskInfo),
    /// 在「系统与诊断 -> 服务与硬件」停止后台时的风险确认窗。
    StopAgentConfirm(StopAgentRiskInfo),
    /// Wi-Fi 卡片「查看 IP 地址」480px 本机多网卡 IP 列表弹窗。
    LocalIpList,
    /// Wi-Fi 卡片「主动连接头显 IP」弹窗（含已发现头显一键连接与手动 IPv4 拨号）。
    ManualPeerConnect,
    /// 选择 `超高清 / 超高清+ / 传奇 / 传奇+` 前拦截弹出的「高画质风险提示」。
    HighQualityConfirm { target: VrResolutionPreset },
    /// 码率停止拖动 500ms 后首次进入 `(推荐码率, 600]` 弹出的「高码率风险提示」。
    HighBitrateWarning {
        bitrate_mbps: u16,
        recommended_mbps: u16,
    },
    /// 码率停止拖动 500ms 后首次 `> 600` 弹出的「超高码率风险警示」（主按钮带 3 秒倒计时门禁）。
    UltraBitrateWarning {
        bitrate_mbps: u16,
        countdown_remaining_secs: u8,
    },
    /// 实验室开启「PICOXR 开发者模式」前的风险确认弹窗。
    DeveloperModeConfirm,
    /// 切换 OpenXR 运行时失败并自动回滚下拉后的提示弹窗。
    OpenXrSwitchFailed { detail: String },
    /// 游戏显示「重置设置」确认弹窗。
    ResetGameSettingsConfirm,
    /// 音频「重置音频设置」确认弹窗。
    ResetAudioSettingsConfirm,
    /// 360×520 VST 环境透视拾色器弹窗。
    VstColorPicker(Box<VstColorPickerSession>),
}

impl UiModalState {
    pub fn is_open(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub fn open_ultra_bitrate_warning(bitrate_mbps: u16) -> Self {
        Self::UltraBitrateWarning {
            bitrate_mbps,
            countdown_remaining_secs: ULTRA_BITRATE_COUNTDOWN_SECS,
        }
    }

    /// 每秒滴答递减超高码率 3 秒强制倒计时；若状态发生变化返回 `true`。
    pub fn tick_ultra_bitrate_countdown(&mut self) -> bool {
        if let Self::UltraBitrateWarning {
            countdown_remaining_secs,
            ..
        } = self
            && *countdown_remaining_secs > 0
        {
            *countdown_remaining_secs -= 1;
            return true;
        }
        false
    }

    /// 超高码率风险警示主按钮是否已解除 3 秒门禁可点击。
    pub fn can_confirm_ultra_bitrate(&self) -> bool {
        matches!(
            self,
            Self::UltraBitrateWarning {
                countdown_remaining_secs: 0,
                ..
            }
        )
    }
}

/// 点击关闭按钮时的策略路由结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloseWindowDecision {
    /// 首次未设定托盘策略，先弹询问窗。
    AskTrayPreference,
    /// 最小化到托盘：发送 `Detach` 后关闭 GUI 窗口，保留后台 `pico-agent` 与托盘。
    DetachToTray,
    /// 存在活跃串流/头显/OpenXR 会话，拦截弹出「串流进行中，是否结束串流并退出？」二次确认窗。
    ConfirmStreamingQuit(StopAgentRiskInfo),
    /// 无活跃会话且后台在线：发送 `ShutdownAgent` 彻底退出。
    ShutdownAgentAndQuit,
    /// 后台已离线：直接关闭退出。
    QuitImmediately,
}

/// 根据本地 `gui.json` 托盘策略、后台在线态与当前活跃会话风险，决定窗口关闭动作。
pub fn decide_window_close_action(
    close_to_tray_pref: Option<bool>,
    service_online: bool,
    daemon_state: &DaemonStateView,
) -> CloseWindowDecision {
    match close_to_tray_pref {
        None => CloseWindowDecision::AskTrayPreference,
        Some(true) => CloseWindowDecision::DetachToTray,
        Some(false) => {
            if !service_online {
                return CloseWindowDecision::QuitImmediately;
            }
            if let Some(risk) = stop_agent_risk_summary(daemon_state) {
                CloseWindowDecision::ConfirmStreamingQuit(risk)
            } else if daemon_state.streaming_telemetry.mode != ActiveStreamingMode::Idle {
                CloseWindowDecision::ConfirmStreamingQuit(StopAgentRiskInfo::from_active(
                    Some(ActiveHeadsetRisk::ActiveStreamingSession),
                    daemon_state.openxr_active_sessions,
                ))
            } else {
                CloseWindowDecision::ShutdownAgentAndQuit
            }
        }
    }
}

/// 页面底部居中 4 秒自动消失的轻量 Toast 通知（用于日志导出结果与反馈）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastNotification {
    pub is_error: bool,
    pub message: String,
    pub expires_at: MonotonicNs,
}

impl ToastNotification {
    pub fn success(message: impl Into<String>, now: MonotonicNs) -> Self {
        Self {
            is_error: false,
            message: message.into(),
            expires_at: now.saturating_add_ns((TOAST_DURATION_MS * 1_000_000) as i64),
        }
    }

    pub fn error(message: impl Into<String>, now: MonotonicNs) -> Self {
        Self {
            is_error: true,
            message: message.into(),
            expires_at: now.saturating_add_ns((TOAST_DURATION_MS * 1_000_000) as i64),
        }
    }

    pub fn is_expired(&self, now: MonotonicNs) -> bool {
        now.saturating_sub_ns(self.expires_at) >= 0
    }
}

/// 追踪监控页面汇总模型（完全由 `DaemonStateView` 与 `DiagnosticFrame::{LinkTelemetry, TrackingTelemetry}` 派生）。
#[derive(Clone, Debug, PartialEq)]
pub struct TrackingMonitorSnapshot {
    pub telemetry: TrackingTelemetryView,
    pub openxr_runtime: OpenXrRuntimeActivationView,
    pub rtt_ms: Option<f64>,
    pub clock_drift_ms: Option<f64>,
    pub rx_kbps: Option<u32>,
    pub hmd_battery_percent: Option<u8>,
    pub left_controller_battery_percent: Option<u8>,
    pub right_controller_battery_percent: Option<u8>,
}

impl TrackingMonitorSnapshot {
    pub fn build(
        daemon: &DaemonStateView,
        live_tracking: Option<&TrackingTelemetrySample>,
        live_link: Option<LinkTelemetrySample>,
        service_online: bool,
    ) -> Self {
        if !service_online {
            return Self {
                telemetry: TrackingTelemetryView::default(),
                openxr_runtime: daemon.openxr_runtime.clone(),
                rtt_ms: None,
                clock_drift_ms: None,
                rx_kbps: None,
                hmd_battery_percent: None,
                left_controller_battery_percent: None,
                right_controller_battery_percent: None,
            };
        }

        let telemetry = live_tracking
            .map(|s| s.telemetry.clone())
            .unwrap_or_else(|| daemon.tracking_telemetry.clone());

        let rtt_us = if telemetry.rtt_us > 0 {
            Some(telemetry.rtt_us)
        } else if telemetry.clock_synced {
            Some(0)
        } else {
            live_link.and_then(|l| (l.rtt_us > 0).then_some(l.rtt_us))
        };
        let clock_drift_ms = if telemetry.clock_synced {
            Some(telemetry.clock_drift_ns as f64 / 1_000_000.0)
        } else {
            None
        };
        let rx_kbps = live_link.and_then(|l| (l.rx_kbps > 0).then_some(l.rx_kbps));
        let (
            hmd_battery_percent,
            left_controller_battery_percent,
            right_controller_battery_percent,
        ) = match &daemon.connection_state {
            ConnectionStateView::Authorized(session) => (
                session.hmd_battery_percent,
                session.left_controller_battery_percent,
                session.right_controller_battery_percent,
            ),
            _ => (None, None, None),
        };

        Self {
            telemetry,
            openxr_runtime: daemon.openxr_runtime.clone(),
            rtt_ms: rtt_us.map(|us| us as f64 / 1_000.0),
            clock_drift_ms,
            rx_kbps,
            hmd_battery_percent,
            left_controller_battery_percent,
            right_controller_battery_percent,
        }
    }

    pub fn effective_streaming(
        daemon: &DaemonStateView,
        live_streaming: Option<&StreamingTelemetrySample>,
        service_online: bool,
    ) -> StreamingTelemetryView {
        if !service_online {
            return StreamingTelemetryView::default();
        }
        live_streaming
            .map(|s| s.telemetry.clone())
            .unwrap_or_else(|| daemon.streaming_telemetry.clone())
    }
}
