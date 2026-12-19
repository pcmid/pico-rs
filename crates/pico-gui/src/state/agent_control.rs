use pico_ipc::control::{ConnectionStateView, DaemonStateView, UiLocale};

use crate::i18n::{self, TextKey, tr};
use crate::ipc_client::ControlLinkStatus;

// =============================================================================
// 后台 pico-agent 一键启停控制状态机
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentServiceStatus {
    Online,
    Starting,
    Stopping,
    Stopped,
    Offline,
}

impl AgentServiceStatus {
    pub const fn allows_mutations(self) -> bool {
        matches!(self, Self::Online)
    }

    pub const fn is_online(self) -> bool {
        matches!(self, Self::Online)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgentLifecyclePhase {
    #[default]
    Idle,
    Starting,
    Stopping,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActiveHeadsetRisk {
    Authorized { hmd_name: String, peer_ip: String },
    AwaitingWirelessConfirm { hmd_name: String, peer_ip: String },
    HandshakingCh0,
    ActiveStreamingSession,
}

impl ActiveHeadsetRisk {
    fn english_summary(&self) -> String {
        match self {
            Self::Authorized { hmd_name, peer_ip } => format!("{hmd_name} ({peer_ip})"),
            Self::AwaitingWirelessConfirm { hmd_name, peer_ip } => {
                format!("{hmd_name} ({peer_ip}, awaiting wireless confirmation)")
            }
            Self::HandshakingCh0 => "headset establishing control channel".to_owned(),
            Self::ActiveStreamingSession => "active streaming session".to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopAgentRiskInfo {
    pub active_headset: Option<ActiveHeadsetRisk>,
    pub active_headset_label: Option<String>,
    pub active_openxr_sessions: u32,
}

impl StopAgentRiskInfo {
    pub fn from_active(
        active_headset: Option<ActiveHeadsetRisk>,
        active_openxr_sessions: u32,
    ) -> Self {
        let active_headset_label = active_headset
            .as_ref()
            .map(ActiveHeadsetRisk::english_summary);
        Self {
            active_headset,
            active_headset_label,
            active_openxr_sessions,
        }
    }

    pub fn risk_lines_for_locale(&self, locale: UiLocale) -> Vec<String> {
        i18n::stop_agent_risk_lines(locale, self)
    }
}

pub fn stop_agent_risk_summary(state: &DaemonStateView) -> Option<StopAgentRiskInfo> {
    let active_headset = match &state.connection_state {
        ConnectionStateView::Authorized(session) => Some(ActiveHeadsetRisk::Authorized {
            hmd_name: session.hmd_name.clone(),
            peer_ip: session.peer_ip.clone(),
        }),
        ConnectionStateView::AwaitingWirelessConfirm(pending) => {
            Some(ActiveHeadsetRisk::AwaitingWirelessConfirm {
                hmd_name: pending.hmd_name.clone(),
                peer_ip: pending.peer_ip.clone(),
            })
        }
        ConnectionStateView::HandshakingCh0 => Some(ActiveHeadsetRisk::HandshakingCh0),
        ConnectionStateView::Disconnected | ConnectionStateView::Ch1Idle => None,
    };

    let active_openxr_sessions = state.openxr_active_sessions;

    if active_headset.is_some() || active_openxr_sessions > 0 {
        Some(StopAgentRiskInfo::from_active(
            active_headset,
            active_openxr_sessions,
        ))
    } else {
        None
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AgentStopConfirmState {
    #[default]
    Hidden,
    Pending(StopAgentRiskInfo),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopRequestOutcome {
    Ignored,
    NeedsConfirmation,
    ProceedImmediately,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopCommandFailure {
    ExpectedDisconnect,
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentNoticeKind {
    StoppedGracefully,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentControlState {
    pub phase: AgentLifecyclePhase,
    pub stopped_intentionally: bool,
    pub last_error: Option<String>,
    pub stop_wait_timed_out: bool,
    pub last_notice_kind: Option<AgentNoticeKind>,
    pub stop_confirm: AgentStopConfirmState,
    startup_autostart_consumed: bool,
}

impl AgentControlState {
    /// 按是否启用打开窗口时的单次后台自动拉起构造初始状态。
    ///
    /// 当 `enable_startup_autostart` 为 `false`（例如设置了 `PICO_GUI_SMOKE_EXIT_MS` 执行单次离线界面冒烟/截图退出）时，
    /// 初始即将 `startup_autostart_consumed` 置为 `true`，仅跳过打开窗口时的自动拉起，保持手动点击启动按钮（`begin_start`）可用。
    pub fn with_startup_autostart(enable_startup_autostart: bool) -> Self {
        Self {
            startup_autostart_consumed: !enable_startup_autostart,
            ..Self::default()
        }
    }

    pub fn last_notice_for_locale(&self, locale: UiLocale) -> Option<&'static str> {
        self.last_notice_kind
            .map(|kind| i18n::agent_notice_message(locale, kind))
    }

    pub fn last_error_for_locale(&self, locale: UiLocale) -> Option<String> {
        if self.stop_wait_timed_out {
            Some(tr(locale, TextKey::AgentStopWaitTimeout).to_owned())
        } else {
            self.last_error.clone()
        }
    }

    pub fn service_status(&self, link: &ControlLinkStatus) -> AgentServiceStatus {
        match self.phase {
            AgentLifecyclePhase::Starting => {
                if link.is_connected() {
                    AgentServiceStatus::Online
                } else {
                    AgentServiceStatus::Starting
                }
            }
            AgentLifecyclePhase::Stopping => AgentServiceStatus::Stopping,
            AgentLifecyclePhase::Idle => {
                if link.is_connected() {
                    AgentServiceStatus::Online
                } else if self.stopped_intentionally {
                    AgentServiceStatus::Stopped
                } else {
                    AgentServiceStatus::Offline
                }
            }
        }
    }

    pub fn is_starting(&self) -> bool {
        self.phase == AgentLifecyclePhase::Starting
    }

    pub fn is_stopping(&self) -> bool {
        self.phase == AgentLifecyclePhase::Stopping
    }

    pub fn can_start(&self, link: &ControlLinkStatus) -> bool {
        !link.is_connected() && self.phase == AgentLifecyclePhase::Idle
    }

    pub fn can_stop(&self, link: &ControlLinkStatus) -> bool {
        link.is_connected() && self.phase == AgentLifecyclePhase::Idle
    }

    pub fn pending_stop_confirm(&self) -> Option<&StopAgentRiskInfo> {
        match &self.stop_confirm {
            AgentStopConfirmState::Hidden => None,
            AgentStopConfirmState::Pending(risk) => Some(risk),
        }
    }

    /// 结算每次打开 `pico-gui` 时的单次后台自动拉起检查：
    /// - `Connecting`：首次连接尚未出结果，保持待检查并返回 `false`；
    /// - `Connected` / `Detached`：后台已在线或界面正在退出，消费本次检查并返回 `false`；
    /// - `OfflineReconnecting`：首次连接确认连不上后台，消费本次检查，仅在当前可启动且非用户主动停止时返回 `true`。
    pub fn take_startup_autostart(&mut self, link: &ControlLinkStatus) -> bool {
        if self.startup_autostart_consumed {
            return false;
        }
        match link {
            ControlLinkStatus::Connecting => false,
            ControlLinkStatus::Connected { .. } | ControlLinkStatus::Detached => {
                self.startup_autostart_consumed = true;
                false
            }
            ControlLinkStatus::OfflineReconnecting { .. } => {
                self.startup_autostart_consumed = true;
                !self.stopped_intentionally && self.can_start(link)
            }
        }
    }

    pub fn begin_start(&mut self, link: &ControlLinkStatus) -> bool {
        if !self.can_start(link) {
            return false;
        }
        self.startup_autostart_consumed = true;
        self.phase = AgentLifecyclePhase::Starting;
        self.stopped_intentionally = false;
        self.last_error = None;
        self.stop_wait_timed_out = false;
        self.last_notice_kind = None;
        self.stop_confirm = AgentStopConfirmState::Hidden;
        true
    }

    pub fn finish_start(&mut self, result: Result<(), String>, current_link: &ControlLinkStatus) {
        if current_link.is_connected() {
            self.phase = AgentLifecyclePhase::Idle;
            self.stopped_intentionally = false;
            self.last_error = None;
            self.stop_wait_timed_out = false;
            return;
        }
        if self.phase != AgentLifecyclePhase::Starting {
            return;
        }
        self.phase = AgentLifecyclePhase::Idle;
        match result {
            Ok(()) => {
                self.stopped_intentionally = false;
                self.last_error = None;
                self.stop_wait_timed_out = false;
            }
            Err(err) => {
                self.last_error = Some(err);
                self.stop_wait_timed_out = false;
                self.last_notice_kind = None;
            }
        }
    }

    pub fn request_stop(
        &mut self,
        link: &ControlLinkStatus,
        state: &DaemonStateView,
    ) -> StopRequestOutcome {
        if !self.can_stop(link) {
            return StopRequestOutcome::Ignored;
        }
        self.startup_autostart_consumed = true;
        if let Some(risk) = stop_agent_risk_summary(state) {
            self.stop_confirm = AgentStopConfirmState::Pending(risk);
            self.last_error = None;
            self.stop_wait_timed_out = false;
            return StopRequestOutcome::NeedsConfirmation;
        }
        self.phase = AgentLifecyclePhase::Stopping;
        self.stop_confirm = AgentStopConfirmState::Hidden;
        self.last_error = None;
        self.stop_wait_timed_out = false;
        self.last_notice_kind = None;
        StopRequestOutcome::ProceedImmediately
    }

    pub fn confirm_stop(&mut self, link: &ControlLinkStatus) -> bool {
        if !link.is_connected() {
            self.stop_confirm = AgentStopConfirmState::Hidden;
            return false;
        }
        if self.phase != AgentLifecyclePhase::Idle
            || !matches!(self.stop_confirm, AgentStopConfirmState::Pending(_))
        {
            return false;
        }
        self.startup_autostart_consumed = true;
        self.stop_confirm = AgentStopConfirmState::Hidden;
        self.phase = AgentLifecyclePhase::Stopping;
        self.last_error = None;
        self.stop_wait_timed_out = false;
        self.last_notice_kind = None;
        true
    }

    pub fn cancel_stop_confirm(&mut self) {
        self.stop_confirm = AgentStopConfirmState::Hidden;
    }

    pub fn finish_stop_command(
        &mut self,
        result: Result<(), StopCommandFailure>,
        current_link: &ControlLinkStatus,
    ) {
        if self.phase != AgentLifecyclePhase::Stopping {
            return;
        }
        match result {
            Ok(()) => {
                self.stopped_intentionally = true;
                self.last_error = None;
                self.stop_wait_timed_out = false;
                if !current_link.is_connected() {
                    self.phase = AgentLifecyclePhase::Idle;
                    self.last_notice_kind = Some(AgentNoticeKind::StoppedGracefully);
                }
            }
            Err(StopCommandFailure::ExpectedDisconnect) => {
                self.phase = AgentLifecyclePhase::Idle;
                self.stopped_intentionally = true;
                self.last_error = None;
                self.stop_wait_timed_out = false;
                self.last_notice_kind = Some(AgentNoticeKind::StoppedGracefully);
            }
            Err(StopCommandFailure::Error(msg)) => {
                self.phase = AgentLifecyclePhase::Idle;
                self.stopped_intentionally = false;
                self.last_error = Some(msg);
                self.stop_wait_timed_out = false;
                self.last_notice_kind = None;
            }
        }
    }

    pub fn finish_stop_wait_timeout(&mut self, current_link: &ControlLinkStatus) {
        if self.phase != AgentLifecyclePhase::Stopping {
            return;
        }
        self.phase = AgentLifecyclePhase::Idle;
        if !current_link.is_connected() {
            self.stopped_intentionally = true;
            self.last_error = None;
            self.stop_wait_timed_out = false;
            self.last_notice_kind = Some(AgentNoticeKind::StoppedGracefully);
        } else {
            self.stopped_intentionally = false;
            self.stop_wait_timed_out = true;
            self.last_error = Some(tr(UiLocale::En, TextKey::AgentStopWaitTimeout).to_owned());
            self.last_notice_kind = None;
        }
    }

    pub fn on_link_status_changed(&mut self, link: &ControlLinkStatus) {
        if link.is_connected() {
            self.startup_autostart_consumed = true;
            if self.phase != AgentLifecyclePhase::Stopping {
                self.phase = AgentLifecyclePhase::Idle;
                self.stopped_intentionally = false;
                self.last_error = None;
                self.stop_wait_timed_out = false;
                self.last_notice_kind = None;
            }
        } else {
            if matches!(link, ControlLinkStatus::Detached) {
                self.startup_autostart_consumed = true;
            }
            self.stop_confirm = AgentStopConfirmState::Hidden;
            if self.phase == AgentLifecyclePhase::Stopping
                && matches!(
                    link,
                    ControlLinkStatus::OfflineReconnecting { .. } | ControlLinkStatus::Detached
                )
            {
                self.phase = AgentLifecyclePhase::Idle;
                self.stopped_intentionally = true;
                self.last_error = None;
                self.stop_wait_timed_out = false;
                self.last_notice_kind = Some(AgentNoticeKind::StoppedGracefully);
            }
        }
    }

    pub fn on_snapshot_updated(&mut self, state: &DaemonStateView) {
        if matches!(self.stop_confirm, AgentStopConfirmState::Pending(_)) {
            match stop_agent_risk_summary(state) {
                Some(updated) => {
                    self.stop_confirm = AgentStopConfirmState::Pending(updated);
                }
                None => {
                    self.stop_confirm = AgentStopConfirmState::Hidden;
                }
            }
        }
    }
}
