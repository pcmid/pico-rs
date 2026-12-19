use std::collections::VecDeque;

use pico_ipc::control::{DiagnosticLogEntry, DiagnosticLogLevel, UiLocale};
use serde::{Deserialize, Serialize};

use super::LOG_BUFFER_CAPACITY;
use crate::i18n;

/// 左侧固定栏一级导航（方案 B：原生 3 项 + 分隔线 + 1 项「系统与诊断」，总计 4 项）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NavPage {
    Device,
    Settings,
    Support,
    SystemDiag,
}

impl NavPage {
    pub const PRIMARY_NATIVE: [Self; 3] = [Self::Device, Self::Settings, Self::Support];
    pub const LINUX_EXTENSIONS: [Self; 1] = [Self::SystemDiag];
    pub const ALL: [Self; 4] = [
        Self::Device,
        Self::Settings,
        Self::Support,
        Self::SystemDiag,
    ];

    pub const fn title_for_locale(self, locale: UiLocale) -> &'static str {
        i18n::nav_page_title(locale, self)
    }

    pub fn from_env_name(raw: &str) -> Option<Self> {
        resolve_initial_route(raw).map(|(page, _)| page)
    }
}

/// 「设置」页顶部 5 胶囊二级导航（严格对齐原生 Windows PICO Connect v20.6.7.8）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SettingsSubTab {
    #[default]
    DesktopDisplay,
    GameDisplay,
    Audio,
    General,
    Lab,
}

impl SettingsSubTab {
    pub const ALL: [Self; 5] = [
        Self::DesktopDisplay,
        Self::GameDisplay,
        Self::Audio,
        Self::General,
        Self::Lab,
    ];

    pub const fn title_for_locale(self, locale: UiLocale) -> &'static str {
        i18n::settings_sub_tab_title(locale, self)
    }
}

/// 「系统与诊断」扩展页顶部 3 胶囊二级导航（方案 B）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SystemDiagSubTab {
    #[default]
    ServiceHardware,
    TrackingLink,
    DiagnosticLogs,
}

impl SystemDiagSubTab {
    pub const ALL: [Self; 3] = [
        Self::ServiceHardware,
        Self::TrackingLink,
        Self::DiagnosticLogs,
    ];

    pub const fn title_for_locale(self, locale: UiLocale) -> &'static str {
        i18n::system_diag_sub_tab_title(locale, self)
    }
}

/// 环境变量 `PICO_GUI_INITIAL_PAGE` 解析后的完整初始路由目标（含可选「设置」子 Tab、「系统与诊断」子视图及能力矩阵展开标记）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitialGuiRoute {
    pub page: NavPage,
    pub settings_sub_tab: Option<SettingsSubTab>,
    pub diag_sub_tab: Option<SystemDiagSubTab>,
    pub expand_caps_matrix: bool,
}

/// 解析环境变量 `PICO_GUI_INITIAL_PAGE` 到完整初始路由（支持全部 5 个设置子 Tab 与系统诊断子视图）。
pub fn resolve_initial_route_full(raw: &str) -> Option<InitialGuiRoute> {
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "device" | "connection" | "connect" => Some(InitialGuiRoute {
            page: NavPage::Device,
            settings_sub_tab: None,
            diag_sub_tab: None,
            expand_caps_matrix: false,
        }),
        "settings" | "setting" | "settings_desktop" | "desktop" => Some(InitialGuiRoute {
            page: NavPage::Settings,
            settings_sub_tab: Some(SettingsSubTab::DesktopDisplay),
            diag_sub_tab: None,
            expand_caps_matrix: false,
        }),
        "settings_game" | "game" => Some(InitialGuiRoute {
            page: NavPage::Settings,
            settings_sub_tab: Some(SettingsSubTab::GameDisplay),
            diag_sub_tab: None,
            expand_caps_matrix: false,
        }),
        "settings_audio" | "audio" => Some(InitialGuiRoute {
            page: NavPage::Settings,
            settings_sub_tab: Some(SettingsSubTab::Audio),
            diag_sub_tab: None,
            expand_caps_matrix: false,
        }),
        "settings_general" | "general" => Some(InitialGuiRoute {
            page: NavPage::Settings,
            settings_sub_tab: Some(SettingsSubTab::General),
            diag_sub_tab: None,
            expand_caps_matrix: false,
        }),
        "settings_lab" | "lab" => Some(InitialGuiRoute {
            page: NavPage::Settings,
            settings_sub_tab: Some(SettingsSubTab::Lab),
            diag_sub_tab: None,
            expand_caps_matrix: false,
        }),
        "support" | "help" => Some(InitialGuiRoute {
            page: NavPage::Support,
            settings_sub_tab: None,
            diag_sub_tab: None,
            expand_caps_matrix: false,
        }),
        "system" | "diag" | "hardware" | "service" => Some(InitialGuiRoute {
            page: NavPage::SystemDiag,
            settings_sub_tab: None,
            diag_sub_tab: Some(SystemDiagSubTab::ServiceHardware),
            expand_caps_matrix: false,
        }),
        "system_caps" | "diag_caps" => Some(InitialGuiRoute {
            page: NavPage::SystemDiag,
            settings_sub_tab: None,
            diag_sub_tab: Some(SystemDiagSubTab::ServiceHardware),
            expand_caps_matrix: true,
        }),
        "tracking" | "track" | "monitor" => Some(InitialGuiRoute {
            page: NavPage::SystemDiag,
            settings_sub_tab: None,
            diag_sub_tab: Some(SystemDiagSubTab::TrackingLink),
            expand_caps_matrix: false,
        }),
        "logs" | "log" => Some(InitialGuiRoute {
            page: NavPage::SystemDiag,
            settings_sub_tab: None,
            diag_sub_tab: Some(SystemDiagSubTab::DiagnosticLogs),
            expand_caps_matrix: false,
        }),
        _ => None,
    }
}

/// 解析环境变量 `PICO_GUI_INITIAL_PAGE` 到一级页与可选「系统与诊断」子视图。
pub fn resolve_initial_route(raw: &str) -> Option<(NavPage, Option<SystemDiagSubTab>)> {
    resolve_initial_route_full(raw).map(|route| (route.page, route.diag_sub_tab))
}

/// 判断 `PICO_GUI_INITIAL_PAGE` 是否要求初始即展开「宿主能力探测矩阵」（仅 `system_caps` / `diag_caps`）。
pub fn should_expand_caps_matrix_for_initial_route(raw: &str) -> bool {
    resolve_initial_route_full(raw).is_some_and(|route| route.expand_caps_matrix)
}

/// 解析环境变量 `PICO_GUI_INITIAL_PAGE` 到 `(一级页, 系统与诊断子视图, 是否默认展开能力探测矩阵)`。
pub fn resolve_initial_route_with_caps(
    raw: &str,
) -> Option<(NavPage, Option<SystemDiagSubTab>, bool)> {
    resolve_initial_route_full(raw)
        .map(|route| (route.page, route.diag_sub_tab, route.expand_caps_matrix))
}

/// 动态日志订阅级别控制器（方案 B 零损耗机制）：
/// - 仅当一级 Tab 为 `系统与诊断` 且子视图为 `诊断日志` 时，才按用户所选过滤级别向 `pico-agent` 提级订阅（`Info/Debug/Trace`）；
/// - 切换到 `服务与硬件` / `追踪与链路` 子视图，或切往 `设备` / `设置` / `帮助中心` 任一一级 Tab，以及重置筛选时，
///   自动恢复为 `Warn` 级别。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogSubscriptionController {
    current_page: NavPage,
    diag_sub_tab: SystemDiagSubTab,
    selected_filter_level: DiagnosticLogLevel,
    active_subscription_level: DiagnosticLogLevel,
}

impl Default for LogSubscriptionController {
    fn default() -> Self {
        Self {
            current_page: NavPage::Device,
            diag_sub_tab: SystemDiagSubTab::ServiceHardware,
            selected_filter_level: DiagnosticLogLevel::default(),
            active_subscription_level: DiagnosticLogLevel::default(),
        }
    }
}

impl LogSubscriptionController {
    pub const fn current_page(&self) -> NavPage {
        self.current_page
    }

    pub const fn diag_sub_tab(&self) -> SystemDiagSubTab {
        self.diag_sub_tab
    }

    pub const fn is_viewing_logs(&self) -> bool {
        matches!(self.current_page, NavPage::SystemDiag)
            && matches!(self.diag_sub_tab, SystemDiagSubTab::DiagnosticLogs)
    }

    pub const fn selected_filter_level(&self) -> DiagnosticLogLevel {
        self.selected_filter_level
    }

    pub const fn active_subscription_level(&self) -> DiagnosticLogLevel {
        self.active_subscription_level
    }

    /// 切换一级导航页；离开「系统与诊断 -> 诊断日志」视图时立即恢复 `Warn`。
    pub fn switch_page(&mut self, next: NavPage) -> Option<DiagnosticLogLevel> {
        let was_viewing_logs = self.is_viewing_logs();
        self.current_page = next;
        let now_viewing_logs = self.is_viewing_logs();
        if was_viewing_logs && !now_viewing_logs {
            self.selected_filter_level = DiagnosticLogLevel::Warn;
            return self.reconcile_subscription();
        }
        None
    }

    /// 切换「系统与诊断」内部子视图；切离 `诊断日志` 子视图时立即恢复 `Warn`。
    pub fn switch_diag_sub_tab(&mut self, next: SystemDiagSubTab) -> Option<DiagnosticLogLevel> {
        let was_viewing_logs = self.is_viewing_logs();
        self.diag_sub_tab = next;
        let now_viewing_logs = self.is_viewing_logs();
        if was_viewing_logs && !now_viewing_logs {
            self.selected_filter_level = DiagnosticLogLevel::Warn;
            return self.reconcile_subscription();
        }
        None
    }

    /// 用户选择日志过滤级别；仅当正在浏览 `诊断日志` 子视图时允许提级 `Info/Debug/Trace`。
    pub fn select_log_level(&mut self, level: DiagnosticLogLevel) -> Option<DiagnosticLogLevel> {
        self.selected_filter_level = level;
        self.reconcile_subscription()
    }

    /// 重置日志筛选条件并立即恢复 `Warn` 订阅级别。
    pub fn reset_filter(&mut self) -> Option<DiagnosticLogLevel> {
        self.selected_filter_level = DiagnosticLogLevel::Warn;
        self.reconcile_subscription()
    }

    fn desired_subscription(&self) -> DiagnosticLogLevel {
        if !self.is_viewing_logs() {
            return DiagnosticLogLevel::Warn;
        }
        match self.selected_filter_level {
            DiagnosticLogLevel::Trace => DiagnosticLogLevel::Trace,
            DiagnosticLogLevel::Debug => DiagnosticLogLevel::Debug,
            DiagnosticLogLevel::Info => DiagnosticLogLevel::Info,
            DiagnosticLogLevel::Warn | DiagnosticLogLevel::Error => DiagnosticLogLevel::Warn,
        }
    }

    fn reconcile_subscription(&mut self) -> Option<DiagnosticLogLevel> {
        let desired = self.desired_subscription();
        if desired != self.active_subscription_level {
            self.active_subscription_level = desired;
            Some(desired)
        } else {
            None
        }
    }
}

pub const fn log_level_label_for_locale(
    locale: UiLocale,
    level: DiagnosticLogLevel,
) -> &'static str {
    i18n::log_level_label(locale, level)
}

pub const fn log_level_short(level: DiagnosticLogLevel) -> &'static str {
    match level {
        DiagnosticLogLevel::Error => "ERROR",
        DiagnosticLogLevel::Warn => "WARN",
        DiagnosticLogLevel::Info => "INFO",
        DiagnosticLogLevel::Debug => "DEBUG",
        DiagnosticLogLevel::Trace => "TRACE",
    }
}

/// 诊断日志环形缓冲与检索状态（级别判断直接复用 `DiagnosticLogLevel::allows`）。
#[derive(Clone, Debug)]
pub struct LogViewerState {
    entries: VecDeque<DiagnosticLogEntry>,
    max_entries: usize,
    pub server_dropped_logs: u64,
    pub client_dropped_logs: u64,
    pub search_query: String,
    pub filter_level: DiagnosticLogLevel,
}

impl Default for LogViewerState {
    fn default() -> Self {
        Self::with_capacity(LOG_BUFFER_CAPACITY)
    }
}

impl LogViewerState {
    pub fn with_capacity(max_entries: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(max_entries.min(256)),
            max_entries: max_entries.max(1),
            server_dropped_logs: 0,
            client_dropped_logs: 0,
            search_query: String::new(),
            filter_level: DiagnosticLogLevel::default(),
        }
    }

    pub fn ingest_batch(&mut self, server_dropped: u64, batch: Vec<DiagnosticLogEntry>) {
        self.server_dropped_logs = self.server_dropped_logs.saturating_add(server_dropped);
        for entry in batch {
            if self.entries.len() == self.max_entries {
                self.entries.pop_front();
            }
            self.entries.push_back(entry);
        }
    }

    pub fn add_client_dropped(&mut self, dropped: u64) {
        self.client_dropped_logs = self.client_dropped_logs.saturating_add(dropped);
    }

    pub fn total_dropped_logs(&self) -> u64 {
        self.server_dropped_logs
            .saturating_add(self.client_dropped_logs)
    }

    pub fn total_entries(&self) -> usize {
        self.entries.len()
    }

    pub fn all_entries(&self) -> impl Iterator<Item = &DiagnosticLogEntry> {
        self.entries.iter()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.server_dropped_logs = 0;
        self.client_dropped_logs = 0;
    }

    pub fn reset_filters(&mut self) {
        self.search_query.clear();
        self.filter_level = DiagnosticLogLevel::default();
    }

    pub fn filtered_entries(&self) -> Vec<&DiagnosticLogEntry> {
        let needle = self.search_query.trim().to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|entry| {
                if !self.filter_level.allows(entry.level) {
                    return false;
                }
                if needle.is_empty() {
                    return true;
                }
                entry.message.to_ascii_lowercase().contains(&needle)
                    || entry.target.to_ascii_lowercase().contains(&needle)
            })
            .collect()
    }
}

/// 判断控制链路状态切换是否需要清除离线期间遗留的 `log_subscription_notice` 横幅。
/// 每次由未连接转为已连接时，握手 `ControlHandshake.initial_log_level` 已自动同步目标日志级别，
/// 因此应立即清除过期的离线提示横幅。
pub const fn should_clear_log_subscription_notice_on_reconnect(
    prev_connected: bool,
    next_connected: bool,
) -> bool {
    !prev_connected && next_connected
}
