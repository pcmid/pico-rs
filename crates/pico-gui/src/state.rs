use std::collections::VecDeque;
use std::ffi::CStr;
use std::net::Ipv4Addr;
use std::path::Path;

use pico_ipc::control::{
    ActiveStreamingMode, ChromaHistoryColor, ConnectionStateView, ControlCommand, DaemonStateView,
    DiagnosticLogEntry, DiagnosticLogLevel, DiscoveredHeadsetView, HostCapabilities,
    HostConnectPolicyView, MAX_VR_BITRATE_STANDARD_MBPS, OpenXrRuntimeActivationView,
    PendingConfirmView, StreamingSettings, StreamingTelemetryView, TrackingTelemetryView, UiLocale,
    VideoCodecCapability, VideoEncoderBackendKind, VrCodecPreference, VrResolutionPreset,
    VstChromaKey, clamp_desktop_mipmap_bias, controller_sensitivity_ui_to_wire, gamma_ui_to_wire,
    gamma_wire_to_ui, parse_manual_peer_endpoint_typed, sharpen_ui_pct_to_wire,
};
use pico_ipc::time::MonotonicNs;
use serde::{Deserialize, Serialize};

use crate::i18n::{self, CapabilityMissingReason, TextKey, tr};
use crate::ipc_client::{
    ControlLinkStatus, LinkTelemetrySample, StateSnapshotEnvelope, StreamingTelemetrySample,
    TrackingTelemetrySample,
};

pub const LOG_BUFFER_CAPACITY: usize = 2_000;
pub const WIRELESS_CONFIRM_TOTAL_MS: u64 = 30_000;
pub const SLIDER_DEBOUNCE_MS: u64 = 200;
pub const BITRATE_WARNING_DELAY_MS: u64 = 500;
pub const ULTRA_BITRATE_COUNTDOWN_SECS: u8 = 3;
pub const TOAST_DURATION_MS: u64 = 4_000;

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

/// 无线 30 秒连接确认弹窗视图状态（直接由 `DaemonStateView` 与单调时钟派生，不依赖一次性事件）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WirelessConfirmModalView {
    pub request_token: u64,
    pub hmd_name: String,
    pub peer_ip: String,
    pub remaining_ms: u64,
    pub remaining_secs: u64,
    pub progress_pct: u8,
}

impl WirelessConfirmModalView {
    pub fn from_snapshot(envelope: &StateSnapshotEnvelope, now: MonotonicNs) -> Option<Self> {
        let ConnectionStateView::AwaitingWirelessConfirm(pending) =
            &envelope.state.connection_state
        else {
            return None;
        };
        Some(Self::from_pending(pending, envelope.observed_at, now))
    }

    pub fn from_pending(
        pending: &PendingConfirmView,
        observed_at: MonotonicNs,
        now: MonotonicNs,
    ) -> Self {
        let elapsed_ns = now.saturating_sub_ns(observed_at).max(0) as u64;
        let elapsed_ms = elapsed_ns / 1_000_000;
        let remaining_ms = pending.remaining_ms.saturating_sub(elapsed_ms);
        let remaining_secs = remaining_ms.div_ceil(1_000);
        let progress_pct =
            ((remaining_ms.min(WIRELESS_CONFIRM_TOTAL_MS) * 100) / WIRELESS_CONFIRM_TOTAL_MS) as u8;
        Self {
            request_token: pending.request_token,
            hmd_name: pending.hmd_name.clone(),
            peer_ip: pending.peer_ip.clone(),
            remaining_ms,
            remaining_secs,
            progress_pct,
        }
    }

    pub fn accept_command(&self) -> ControlCommand {
        ControlCommand::RespondWirelessConfirm {
            request_token: self.request_token,
            accept: true,
        }
    }

    pub fn reject_command(&self) -> ControlCommand {
        ControlCommand::RespondWirelessConfirm {
            request_token: self.request_token,
            accept: false,
        }
    }
}

/// 手动输入头显 IPv4（可选 `:端口`）的表单状态，直接复用 `pico_ipc::control::parse_manual_peer_endpoint`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManualIpConnectState {
    pub input: String,
    pub in_flight: bool,
    pub validation_error: Option<String>,
    pub feedback: Option<Result<String, String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedManualTarget {
    pub peer_ip: String,
    pub peer_port: Option<u16>,
}

pub fn validate_manual_ipv4_target_for_locale(
    raw: &str,
    locale: UiLocale,
) -> Result<ParsedManualTarget, String> {
    let (ip, peer_port) = parse_manual_peer_endpoint_typed(raw)
        .map_err(|err| i18n::manual_peer_error_message(locale, &err))?;
    Ok(ParsedManualTarget {
        peer_ip: ip.to_string(),
        peer_port,
    })
}

/// 本机局域网网卡与 IPv4 地址条目（供设备页 Wi-Fi 卡片与「查看 IP 地址」弹窗使用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalIpv4Interface {
    pub iface_name: String,
    pub ipv4: String,
    pub is_wireless: bool,
}

/// 按局域网物理优先规则对网卡名称与无线标记划分显示优先级档位：
/// - `0`：物理无线网卡（`wl*` / `wlan*`，或非虚拟/隧道名称且探测为无线）
/// - `1`：物理有线网卡（`en*` / `eth*`）
/// - `2`：其他非虚拟/隧道网卡
/// - `3`：容器/虚拟网桥与 VPN/隧道接口（`br-*`、`docker*`、`veth*`、`virbr*`、`podman*`、
///   `cni*`、`flannel*`、`cali*`、`lxcbr*`、`tun*`、`tap*`、`wg*`、`tailscale*`、`utun*`、
///   `vmnet*`、`vboxnet*`），统一沉底降权。
pub fn local_interface_priority_tier(iface_name: &str, is_wireless: bool) -> u8 {
    let lower = iface_name.to_ascii_lowercase();
    const VIRTUAL_OR_TUNNEL_PREFIXES: &[&str] = &[
        "br-",
        "docker",
        "veth",
        "virbr",
        "podman",
        "cni",
        "flannel",
        "cali",
        "lxcbr",
        "tun",
        "tap",
        "wg",
        "tailscale",
        "utun",
        "vmnet",
        "vboxnet",
    ];
    if VIRTUAL_OR_TUNNEL_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return 3;
    }
    if is_wireless || lower.starts_with("wl") || lower.starts_with("wlan") {
        return 0;
    }
    if lower.starts_with("en") || lower.starts_with("eth") {
        return 1;
    }
    2
}

/// 按物理局域网网卡优先（无线 -> 有线 -> 其他 -> 虚拟网桥/隧道沉底）排序，同档按接口名字典序与 IPv4 升序排列。
pub fn sort_local_ipv4_interfaces(interfaces: &mut [LocalIpv4Interface]) {
    interfaces.sort_by(|a, b| {
        let tier_a = local_interface_priority_tier(&a.iface_name, a.is_wireless);
        let tier_b = local_interface_priority_tier(&b.iface_name, b.is_wireless);
        tier_a
            .cmp(&tier_b)
            .then_with(|| a.iface_name.cmp(&b.iface_name))
            .then_with(|| a.ipv4.cmp(&b.ipv4))
    });
}

/// 枚举本机已启用的非回环 IPv4 网卡列表（按物理无线/有线局域网优先、虚拟网桥与隧道沉底排序；
/// 无线状态通过 `/sys/class/net/<iface>/wireless` 实测判定）。
pub fn enumerate_local_ipv4_interfaces() -> Vec<LocalIpv4Interface> {
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `ifap` 为有效栈指针，成功返回时必调用 `freeifaddrs`。
    if unsafe { libc::getifaddrs(&raw mut ifap) } != 0 || ifap.is_null() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut cur = ifap;
    while !cur.is_null() {
        // SAFETY: 遍历内核返回的 `ifaddrs` 链表。
        let ifa = unsafe { &*cur };
        let is_up = (ifa.ifa_flags & (libc::IFF_UP as u32)) != 0;
        let is_loopback = (ifa.ifa_flags & (libc::IFF_LOOPBACK as u32)) != 0;
        if is_up && !is_loopback && !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null() {
            let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
            if family == libc::AF_INET {
                let sin = unsafe { &*(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() {
                    let iface_name = unsafe { CStr::from_ptr(ifa.ifa_name) }
                        .to_string_lossy()
                        .into_owned();
                    let ipv4 = ip.to_string();
                    if !out
                        .iter()
                        .any(|e: &LocalIpv4Interface| e.iface_name == iface_name && e.ipv4 == ipv4)
                    {
                        let is_wireless =
                            Path::new(&format!("/sys/class/net/{iface_name}/wireless")).exists();
                        out.push(LocalIpv4Interface {
                            iface_name,
                            ipv4,
                            is_wireless,
                        });
                    }
                }
            }
        }
        cur = ifa.ifa_next;
    }

    // SAFETY: 释放 `getifaddrs` 分配的链表。
    unsafe {
        libc::freeifaddrs(ifap);
    }

    sort_local_ipv4_interfaces(&mut out);
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcNetworkKind {
    Wired,
    Wireless,
    Unknown,
}

/// 根据本机网卡列表与当前直连端点 IP 判定 PC 联网类型。
pub fn detect_pc_network_kind(
    ifaces: &[LocalIpv4Interface],
    manual_detect_endpoint: Option<&str>,
) -> PcNetworkKind {
    let endpoint_ip = manual_detect_endpoint
        .and_then(|ep| ep.split(':').next())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(ip) = endpoint_ip
        && let Some(found) = ifaces.iter().find(|item| item.ipv4 == ip)
    {
        return if found.is_wireless {
            PcNetworkKind::Wireless
        } else {
            PcNetworkKind::Wired
        };
    }
    if let Some(first) = ifaces.first() {
        return if first.is_wireless {
            PcNetworkKind::Wireless
        } else {
            PcNetworkKind::Wired
        };
    }
    PcNetworkKind::Unknown
}

pub fn detect_pc_network_mode_for_locale(
    ifaces: &[LocalIpv4Interface],
    manual_detect_endpoint: Option<&str>,
    locale: UiLocale,
) -> &'static str {
    i18n::pc_network_mode_label(
        locale,
        detect_pc_network_kind(ifaces, manual_detect_endpoint),
    )
}

/// 桌面串流性能面板展示用的无线/有线链路遥测格式化结果（未收到上报或有线场景下回退 `"N/A"`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopPerfLinkDisplay {
    pub wired_bandwidth: String,
    pub wifi_band: String,
    pub wifi_bandwidth: String,
    pub network_strength: String,
}

/// 格式化桌面串流性能面板中的无线/有线链路遥测字段（未收到上报或有线场景下回退 `"N/A"`）。
pub fn format_desktop_perf_link_telemetry(
    stream: &StreamingTelemetryView,
    locale: UiLocale,
) -> DesktopPerfLinkDisplay {
    let wired_bandwidth = stream
        .wired_bandwidth
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("N/A")
        .to_owned();
    let wifi_band = match (
        stream
            .wifi_band
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        stream
            .wifi_channel
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        (Some(band), Some(ch)) => format!("{band} (Ch {ch})"),
        (Some(band), None) => band.to_owned(),
        (None, Some(ch)) => format!("Ch {ch}"),
        (None, None) => "N/A".to_owned(),
    };
    let wifi_bandwidth = stream
        .wifi_link_speed
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("N/A")
        .to_owned();
    let network_strength = if let Some(dbm) = stream.wifi_rssi_dbm {
        i18n::format_wifi_signal_strength(locale, dbm)
    } else if let Some(raw) = stream
        .wifi_rssi_raw
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        raw.to_owned()
    } else {
        "N/A".to_owned()
    };
    DesktopPerfLinkDisplay {
        wired_bandwidth,
        wifi_band,
        wifi_bandwidth,
        network_strength,
    }
}

/// 格式化单路桌面串流显示器的帧率展示（区分实时推流帧率与协商目标帧率）。
pub fn format_desktop_display_fps(
    disp: &pico_ipc::control::DesktopDisplayStreamStatView,
) -> String {
    if disp.target_fps > 0 && disp.target_fps != disp.fps {
        format!("{} / {} fps", disp.fps, disp.target_fps)
    } else {
        format!("{} fps", disp.fps)
    }
}

/// 将码率（kbps）自动格式化为原生风格的 `Kbps` 或 `Mbps`。
pub fn format_bitrate_kbps(kbps: u32) -> String {
    if kbps == 0 {
        "0 Kbps".to_owned()
    } else if kbps >= 1_000 {
        format!("{:.1} Mbps", f64::from(kbps) / 1_000.0)
    } else {
        format!("{kbps} Kbps")
    }
}

/// 生成局域网已发现头显条目的展示标题。
pub fn discovered_headset_display_title_for_locale(
    hmd: &DiscoveredHeadsetView,
    locale: UiLocale,
) -> String {
    if let Some(name) = hmd
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return name.to_owned();
    }
    let sid = hmd.service_id.trim();
    i18n::format_discovered_headset_fallback(locale, sid)
}

/// 判断已发现局域网头显条目是否与当前已授权连接（`Authorized`）会话处于同一 `peer_ip`。
pub fn is_discovered_headset_connected(
    hmd: &DiscoveredHeadsetView,
    connection_state: &ConnectionStateView,
) -> bool {
    matches!(
        connection_state,
        ConnectionStateView::Authorized(session) if !hmd.peer_ip.is_empty() && session.peer_ip == hmd.peer_ip
    )
}

/// 将时钟同步漂移毫秒值格式化为简洁单行文案（自适应量级、避免 `-0.00 ms` 抖动与窄格截断）。
pub fn format_clock_drift_ms(ms: f64) -> String {
    if !ms.is_finite() {
        return "—".to_owned();
    }
    let abs = ms.abs();
    if abs < 0.005 {
        "0.00 ms".to_owned()
    } else if abs < 1_000.0 {
        format!("{ms:+.2} ms")
    } else if abs < 60_000.0 {
        format!("{:+.2} s", ms / 1_000.0)
    } else if abs < 3_600_000.0 {
        format!("{:+.1} min", ms / 60_000.0)
    } else {
        format!("{:+.1} h", ms / 3_600_000.0)
    }
}

/// 将单调时钟平滑对齐后的残余偏移（纳秒）格式化为紧凑单行主指标文案（稳态亚毫秒如 `+0.08 ms` / `0.00 ms`，
/// 极端异常时自适应切换单位，确保在 4 列窄指标格中绝不溢出截断）。
pub fn format_clock_residual_offset_ns(residual_offset_ns: i64) -> String {
    let ms = residual_offset_ns as f64 / 1_000_000.0;
    let abs_ms = ms.abs();
    if abs_ms < 0.005 {
        "0.00 ms".to_owned()
    } else if abs_ms < 1_000.0 {
        format!("{ms:+.2} ms")
    } else if abs_ms < 60_000.0 {
        format!("{:+.2} s", ms / 1_000.0)
    } else if abs_ms < 3_600_000.0 {
        format!("{:+.1} min", ms / 60_000.0)
    } else if abs_ms < 259_200_000.0 {
        format!("{:+.1} h", ms / 3_600_000.0)
    } else {
        format!("{:+.1} d", ms / 86_400_000.0)
    }
}

/// 将双端 `CLOCK_MONOTONIC` 基线开机差（纳秒）按量级自适应格式化为简洁可读单位：
/// - `< 1 s` -> `ms`（如 `+12.5 ms`）
/// - `< 60 s` -> `s`（如 `+18.4 s`）
/// - `< 60 min` -> `min`（如 `+25.3 min`）
/// - `< 72 h` -> `h`（如 `142_962_580_948_500 ns` -> `+39.7 h`）
/// - `>= 72 h` -> `d`（如 `+5.2 d`）
pub fn format_monotonic_baseline_delta_ns(aligned_offset_ns: i64) -> String {
    let secs = aligned_offset_ns as f64 / 1_000_000_000.0;
    let abs_s = secs.abs();
    if abs_s < 1.0 {
        let ms = aligned_offset_ns as f64 / 1_000_000.0;
        if ms.abs() < 0.05 {
            "0.0 ms".to_owned()
        } else {
            format!("{ms:+.1} ms")
        }
    } else if abs_s < 60.0 {
        format!("{secs:+.1} s")
    } else if abs_s < 3_600.0 {
        format!("{:+.1} min", secs / 60.0)
    } else if abs_s < 259_200.0 {
        format!("{:+.1} h", secs / 3_600.0)
    } else {
        format!("{:+.1} d", secs / 86_400.0)
    }
}

/// 断开按钮的启用态与中文说明（严格与后台 `disconnect_enabled` 和连接在线状态同步）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisconnectControlState {
    pub enabled: bool,
    pub button_label: &'static str,
    pub hint: &'static str,
}

pub fn compute_disconnect_control_for_locale(
    link: &ControlLinkStatus,
    snapshot: &DaemonStateView,
    locale: UiLocale,
) -> DisconnectControlState {
    if !link.is_connected() {
        return DisconnectControlState {
            enabled: false,
            button_label: tr(locale, TextKey::BtnDisconnect),
            hint: tr(locale, TextKey::DisconnectHintOffline),
        };
    }

    match (&snapshot.connection_state, snapshot.disconnect_enabled) {
        (ConnectionStateView::Authorized(_), true) => DisconnectControlState {
            enabled: true,
            button_label: tr(locale, TextKey::BtnDisconnect),
            hint: tr(locale, TextKey::DisconnectHintAuthorized),
        },
        (ConnectionStateView::AwaitingWirelessConfirm(_), true) => DisconnectControlState {
            enabled: true,
            button_label: tr(locale, TextKey::BtnReject),
            hint: tr(locale, TextKey::DisconnectHintPendingConfirm),
        },
        (ConnectionStateView::Ch1Idle, _) => DisconnectControlState {
            enabled: false,
            button_label: tr(locale, TextKey::BtnDisconnect),
            hint: tr(locale, TextKey::DisconnectHintCh1Idle),
        },
        (ConnectionStateView::HandshakingCh0, _) => DisconnectControlState {
            enabled: false,
            button_label: tr(locale, TextKey::BtnDisconnect),
            hint: tr(locale, TextKey::DisconnectHintHandshaking),
        },
        _ => DisconnectControlState {
            enabled: false,
            button_label: tr(locale, TextKey::BtnDisconnect),
            hint: tr(locale, TextKey::DisconnectHintDisconnected),
        },
    }
}

/// 根据当前活跃会话的实际连接形态判断是否为有线 DP-VR 直连。
pub fn is_active_session_dp_vr(state: &DaemonStateView) -> bool {
    matches!(
        &state.connection_state,
        ConnectionStateView::Authorized(session) if session.is_dp_vr
    )
}

/// 检查当前活跃的 Linux Vulkan Video VR 编码管线是否真实支持指定编码方式。
///
/// - 后台接入 AV1 编码管线前，`VrCodecPreference::Av1` 始终返回 `false`；
/// - `H.264` / `HEVC` / `HEVC 10-bit` 直接依据 `HostCapabilities.video_and_memory.supported_codecs` 判断。
pub fn is_vr_codec_supported(caps: &HostCapabilities, codec: VrCodecPreference) -> bool {
    let cap = match codec {
        VrCodecPreference::Avc => VideoCodecCapability::H264,
        VrCodecPreference::Hevc => VideoCodecCapability::Hevc,
        VrCodecPreference::Hevc10Bit => VideoCodecCapability::Hevc10Bit,
        VrCodecPreference::Av1 => return false,
    };
    caps.video_and_memory.supported_codecs.contains(&cap)
}

pub fn vr_codec_disabled_reason_kind(
    caps: &HostCapabilities,
    codec: VrCodecPreference,
) -> Option<i18n::VrCodecDisabledReason> {
    if codec == VrCodecPreference::Av1 {
        return Some(i18n::VrCodecDisabledReason::Av1PipelineNotIntegrated);
    }
    if is_vr_codec_supported(caps, codec) {
        return None;
    }
    let vm = &caps.video_and_memory;
    if vm.supported_codecs.is_empty() && vm.available_encoder_backends.is_empty() {
        return Some(i18n::VrCodecDisabledReason::CapabilitiesPendingOrUnavailable);
    }
    if !vm
        .available_encoder_backends
        .contains(&VideoEncoderBackendKind::VulkanVideo)
    {
        return Some(i18n::VrCodecDisabledReason::VulkanVideoBackendUnavailable);
    }
    Some(i18n::VrCodecDisabledReason::GpuUnsupported(codec))
}

pub fn vr_codec_disabled_reason_for_locale(
    caps: &HostCapabilities,
    codec: VrCodecPreference,
    locale: UiLocale,
) -> Option<&'static str> {
    vr_codec_disabled_reason_kind(caps, codec)
        .map(|reason| i18n::vr_codec_disabled_reason_detail(locale, reason))
}

/// 单个宿主能力开关状态（完全由运行时 `HostCapabilities` 派生，绝不硬编码显卡型号或合成器名字）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityGate {
    pub available: bool,
    pub disabled_reason: Option<&'static str>,
}

impl CapabilityGate {
    fn enabled() -> Self {
        Self {
            available: true,
            disabled_reason: None,
        }
    }

    fn disabled(reason: &'static str) -> Self {
        Self {
            available: false,
            disabled_reason: Some(reason),
        }
    }
}

/// 基于 `DaemonStateView.host_capabilities` 动态生成的设置页控件能力门控。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCapabilityGates {
    pub clipboard_sync: CapabilityGate,
    pub audio_pipeline: CapabilityGate,
    pub host_input_capture: CapabilityGate,
}

impl HostCapabilityGates {
    pub fn from_capabilities_for_locale(caps: &HostCapabilities, locale: UiLocale) -> Self {
        Self {
            clipboard_sync: if caps.desktop_portal.wayland_clipboard {
                CapabilityGate::enabled()
            } else {
                CapabilityGate::disabled(i18n::capability_disabled_reason(
                    locale,
                    CapabilityMissingReason::ClipboardSync,
                ))
            },
            audio_pipeline: if caps.desktop_portal.pipewire_audio {
                CapabilityGate::enabled()
            } else {
                CapabilityGate::disabled(i18n::capability_disabled_reason(
                    locale,
                    CapabilityMissingReason::AudioPipeline,
                ))
            },
            host_input_capture: if caps.desktop_portal.supports_host_input_capture() {
                CapabilityGate::enabled()
            } else {
                CapabilityGate::disabled(i18n::capability_disabled_reason(
                    locale,
                    CapabilityMissingReason::HostInputCapture,
                ))
            },
        }
    }
}

pub fn format_encoder_backends_for_locale(
    backends: &[VideoEncoderBackendKind],
    locale: UiLocale,
) -> String {
    if backends.is_empty() {
        return tr(locale, TextKey::NotDetected).to_owned();
    }
    backends
        .iter()
        .map(|b| match b {
            VideoEncoderBackendKind::VulkanVideo => "Vulkan Video",
        })
        .collect::<Vec<_>>()
        .join(" / ")
}

pub fn format_supported_codecs_for_locale(
    codecs: &[VideoCodecCapability],
    locale: UiLocale,
) -> String {
    if codecs.is_empty() {
        return tr(locale, TextKey::NotDetected).to_owned();
    }
    codecs
        .iter()
        .map(|c| match c {
            VideoCodecCapability::H264 => "H.264",
            VideoCodecCapability::Hevc => "HEVC",
            VideoCodecCapability::Hevc10Bit => "HEVC 10-bit",
        })
        .collect::<Vec<_>>()
        .join(" / ")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditableConnectPolicy {
    pub confirm_wireless_connect: bool,
    pub auto_connect: bool,
    pub auto_km_reverse_control: bool,
}

impl From<&HostConnectPolicyView> for EditableConnectPolicy {
    fn from(view: &HostConnectPolicyView) -> Self {
        Self {
            confirm_wireless_connect: view.confirm_wireless_connect,
            auto_connect: view.auto_connect,
            auto_km_reverse_control: view.auto_km_reverse_control,
        }
    }
}

impl EditableConnectPolicy {
    pub fn to_command(&self) -> ControlCommand {
        ControlCommand::UpdateConnectPolicy {
            confirm_wireless_connect: self.confirm_wireless_connect,
            auto_connect: self.auto_connect,
            auto_km_reverse_control: self.auto_km_reverse_control,
        }
    }
}

/// 码率滑块停止拖动 `500ms` 后的风险警示检查结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitrateWarningOutcome {
    None,
    HighBitrate {
        bitrate_mbps: u16,
        recommended_mbps: u16,
    },
    UltraBitrate {
        bitrate_mbps: u16,
    },
}

/// `SettingsFormState` 单字段防抖/在途位掩码（0..25 为 `StreamingSettings`，25..28 为 `EditableConnectPolicy`）。
const FIELD_DESKTOP_SHARPEN: u32 = 1 << 0;
const FIELD_DESKTOP_MIPMAP: u32 = 1 << 1;
const FIELD_GAME_BITRATE: u32 = 1 << 5;
const FIELD_GAME_SHARPEN: u32 = 1 << 9;
const FIELD_GAME_GAMMA_UI: u32 = 1 << 11;
const FIELD_GAME_COLOR_MODE: u32 = 1 << 12;
const FIELD_GAME_SENSITIVITY: u32 = 1 << 18;
const FIELD_AUDIO_MIC_VOLUME: u32 = 1 << 23;

const FIELD_POLICY_CONFIRM_WIRELESS: u32 = 1 << 25;
const FIELD_POLICY_AUTO_CONNECT: u32 = 1 << 26;
const FIELD_POLICY_AUTO_KM: u32 = 1 << 27;

macro_rules! streaming_field_ops {
    (
        eq: [ $( ($bit:expr, $field:ident) ),* $(,)? ],
        f64: [ $( ($fbit:expr, $ffield:ident) ),* $(,)? ]
    ) => {
        fn diff_streaming_mask(a: &StreamingSettings, b: &StreamingSettings) -> u32 {
            let mut m = 0u32;
            $( if a.$field != b.$field { m |= 1u32 << $bit; } )*
            $( if (a.$ffield - b.$ffield).abs() > 1e-9 { m |= 1u32 << $fbit; } )*
            m
        }

        fn copy_unlocked_streaming_fields(
            dst: &mut StreamingSettings,
            src: &StreamingSettings,
            locked_mask: u32,
        ) {
            $( if locked_mask & (1u32 << $bit) == 0 { dst.$field = src.$field.clone(); } )*
            $( if locked_mask & (1u32 << $fbit) == 0 { dst.$ffield = src.$ffield; } )*
        }
    };
}

streaming_field_ops!(
    eq: [
        (0, desktop_sharpen_pct),
        (2, desktop_clipboard),
        (3, game_performance_panel),
        (4, game_resolution),
        (5, game_bitrate),
        (6, game_codec),
        (7, game_frame_buffer),
        (8, game_asw),
        (9, game_sharpen_pct),
        (10, game_super_resolution),
        (12, game_color_mode),
        (13, developer_mode),
        (14, alpha_enabled),
        (15, depth_enabled),
        (16, vst_chroma_key),
        (17, game_hand_tracking),
        (18, game_controller_sensitivity_pct),
        (19, game_face_tracking),
        (20, game_auto_bitrate),
        (21, audio_desktop_spatial_enabled),
        (22, audio_mic_enabled),
        (23, audio_mic_volume_pct),
        (24, audio_output),
    ],
    f64: [
        (1, desktop_mipmap_bias),
        (11, game_gamma_ui),
    ]
);

fn diff_policy_mask(a: &EditableConnectPolicy, b: &EditableConnectPolicy) -> u32 {
    let mut m = 0u32;
    if a.confirm_wireless_connect != b.confirm_wireless_connect {
        m |= FIELD_POLICY_CONFIRM_WIRELESS;
    }
    if a.auto_connect != b.auto_connect {
        m |= FIELD_POLICY_AUTO_CONNECT;
    }
    if a.auto_km_reverse_control != b.auto_km_reverse_control {
        m |= FIELD_POLICY_AUTO_KM;
    }
    m
}

fn copy_unlocked_policy_fields(
    dst: &mut EditableConnectPolicy,
    src: &EditableConnectPolicy,
    locked_mask: u32,
) {
    if locked_mask & FIELD_POLICY_CONFIRM_WIRELESS == 0 {
        dst.confirm_wireless_connect = src.confirm_wireless_connect;
    }
    if locked_mask & FIELD_POLICY_AUTO_CONNECT == 0 {
        dst.auto_connect = src.auto_connect;
    }
    if locked_mask & FIELD_POLICY_AUTO_KM == 0 {
        dst.auto_km_reverse_control = src.auto_km_reverse_control;
    }
}

fn reconcile_coupled_streaming_fields(draft: &mut StreamingSettings, locked_mask: u32) {
    if locked_mask & FIELD_GAME_COLOR_MODE != 0
        && draft.game_color_mode == pico_ipc::control::ColorMode::None
    {
        draft.game_gamma_ui = pico_ipc::control::COLOR_MODE_NONE_LINKED_UI_GAMMA;
    }
    draft
        .game_bitrate
        .clamp_for(draft.game_resolution, draft.game_codec);
}

/// 原生即改即发 + 滑块防抖自动下发设置状态机（彻底移除底部手动保存/放弃栏）。
///
/// - 所有 `Switch` 与 `Select/Popover` 变更后立即校验并输出 `ControlCommand` 下发；
/// - 所有连续 `Slider` / 数值输入与色彩拾取参数更新本地显示并递增防抖序号，定时器到期后自动下发；
/// - `sync_from_daemon` 按单字段合并：仅保留当前处于防抖或在途写请求中的字段草稿，其余字段实时合入后台新快照；
/// - 所有数值校验与线缆换算 100% 复用 `pico_ipc::control` 导出纯函数。
#[derive(Clone, Debug)]
pub struct SettingsFormState {
    pub draft_streaming: StreamingSettings,
    pub draft_policy: EditableConnectPolicy,
    pub committed_streaming: StreamingSettings,
    pub committed_policy: EditableConnectPolicy,
    clean_streaming: StreamingSettings,
    debounced_mask: u32,
    staged_write_mask: u32,
    next_write_id: u64,
    in_flight_masks: Vec<(u64, u32)>,
    field_applied_write_id: [u64; 28],
    pub pending_debounce_seq: Option<u64>,
    next_debounce_seq: u64,
    pub in_flight_writes: u32,
    bitrate_warning_seq: u64,
    pub warned_high_bitrate_session: bool,
    pub warned_ultra_bitrate_session: bool,
    pub validation_error: Option<String>,
    pub submit_feedback: Option<Result<String, String>>,
}

impl Default for SettingsFormState {
    fn default() -> Self {
        let initial = DaemonStateView::default();
        Self::from_daemon_state(&initial)
    }
}

impl SettingsFormState {
    pub fn from_daemon_state(state: &DaemonStateView) -> Self {
        let policy = EditableConnectPolicy::from(&state.connect_policy);
        Self {
            draft_streaming: state.streaming_settings.clone(),
            draft_policy: policy.clone(),
            committed_streaming: state.streaming_settings.clone(),
            committed_policy: policy,
            clean_streaming: state.streaming_settings.clone(),
            debounced_mask: 0,
            staged_write_mask: 0,
            next_write_id: 0,
            in_flight_masks: Vec::new(),
            field_applied_write_id: [0; 28],
            pending_debounce_seq: None,
            next_debounce_seq: 0,
            in_flight_writes: 0,
            bitrate_warning_seq: 0,
            warned_high_bitrate_session: false,
            warned_ultra_bitrate_session: false,
            validation_error: None,
            submit_feedback: None,
        }
    }

    pub fn has_pending_sync(&self) -> bool {
        self.pending_debounce_seq.is_some() || self.in_flight_writes > 0
    }

    fn in_flight_mask_union(&self) -> u32 {
        self.in_flight_masks
            .iter()
            .fold(0u32, |acc, &(_, m)| acc | m)
    }

    fn newer_in_flight_mask(&self, write_id: u64) -> u32 {
        self.in_flight_masks
            .iter()
            .filter(|&&(wid, _)| wid > write_id)
            .fold(0u32, |acc, &(_, m)| acc | m)
    }

    fn superseded_completed_mask(&self, write_id: u64) -> u32 {
        let mut mask = 0u32;
        for (bit, &applied_wid) in self.field_applied_write_id.iter().enumerate() {
            if applied_wid >= write_id {
                mask |= 1u32 << bit;
            }
        }
        mask
    }

    fn filter_and_record_completed_mask(&mut self, write_id: Option<u64>, raw_mask: u32) -> u32 {
        let Some(id) = write_id else {
            return raw_mask;
        };
        let excluded = self.newer_in_flight_mask(id) | self.superseded_completed_mask(id);
        let effective = raw_mask & !excluded;
        for (bit, slot) in self.field_applied_write_id.iter_mut().enumerate() {
            if (effective & (1u32 << bit)) != 0 {
                *slot = id;
            }
        }
        effective
    }

    fn locked_mask(&self) -> u32 {
        let active_debounce = if self.pending_debounce_seq.is_some() {
            self.debounced_mask
        } else {
            0
        };
        active_debounce | self.in_flight_mask_union()
    }

    /// 收到后台新快照时更新已提交基线，并按单字段合并未处于防抖或在途写请求中的字段。
    pub fn sync_from_daemon(&mut self, state: &DaemonStateView) {
        if self.pending_debounce_seq.is_none() {
            self.debounced_mask = 0;
        }
        let remote_policy = EditableConnectPolicy::from(&state.connect_policy);
        self.committed_streaming = state.streaming_settings.clone();
        self.committed_policy = remote_policy.clone();

        let locked = self.locked_mask();
        copy_unlocked_streaming_fields(
            &mut self.draft_streaming,
            &state.streaming_settings,
            locked,
        );
        copy_unlocked_streaming_fields(
            &mut self.clean_streaming,
            &state.streaming_settings,
            locked,
        );
        reconcile_coupled_streaming_fields(&mut self.draft_streaming, locked);
        reconcile_coupled_streaming_fields(&mut self.clean_streaming, locked);
        copy_unlocked_policy_fields(&mut self.draft_policy, &remote_policy, locked);
        if locked == 0 {
            self.validation_error = None;
        }
    }

    pub fn begin_tracked_write(&mut self) -> u64 {
        self.next_write_id = self.next_write_id.saturating_add(1);
        let id = self.next_write_id;
        let mut mask = std::mem::take(&mut self.staged_write_mask);
        if mask == 0 {
            mask = diff_streaming_mask(&self.committed_streaming, &self.draft_streaming)
                | diff_policy_mask(&self.committed_policy, &self.draft_policy);
        }
        self.in_flight_masks.push((id, mask));
        self.in_flight_writes = self.in_flight_writes.saturating_add(1);
        id
    }

    pub fn begin_write(&mut self) {
        let _ = self.begin_tracked_write();
    }

    fn take_in_flight_mask(&mut self, write_id: Option<u64>) -> u32 {
        self.in_flight_writes = self.in_flight_writes.saturating_sub(1);
        if let Some(id) = write_id
            && let Some(pos) = self.in_flight_masks.iter().position(|&(wid, _)| wid == id)
        {
            return self.in_flight_masks.remove(pos).1;
        }
        if !self.in_flight_masks.is_empty() {
            self.in_flight_masks.remove(0).1
        } else {
            !0u32
        }
    }

    fn finish_streaming_ok(&mut self, write_id: Option<u64>, applied: StreamingSettings) {
        let raw_mask = self.take_in_flight_mask(write_id);
        let mask = self.filter_and_record_completed_mask(write_id, raw_mask);
        copy_unlocked_streaming_fields(&mut self.committed_streaming, &applied, !mask);
        self.validation_error = None;
        self.submit_feedback = None;
    }

    pub fn finish_tracked_streaming_write_ok(&mut self, write_id: u64, applied: StreamingSettings) {
        self.finish_streaming_ok(Some(write_id), applied);
    }

    pub fn finish_streaming_write_ok(&mut self, applied: StreamingSettings) {
        self.finish_streaming_ok(None, applied);
    }

    fn finish_policy_ok(&mut self, write_id: Option<u64>, applied: EditableConnectPolicy) {
        let raw_mask = self.take_in_flight_mask(write_id);
        let mask = self.filter_and_record_completed_mask(write_id, raw_mask);
        copy_unlocked_policy_fields(&mut self.committed_policy, &applied, !mask);
        self.validation_error = None;
        self.submit_feedback = None;
    }

    pub fn finish_tracked_policy_write_ok(
        &mut self,
        write_id: u64,
        applied: EditableConnectPolicy,
    ) {
        self.finish_policy_ok(Some(write_id), applied);
    }

    pub fn finish_policy_write_ok(&mut self, applied: EditableConnectPolicy) {
        self.finish_policy_ok(None, applied);
    }

    pub fn finish_tracked_write_err(
        &mut self,
        write_id: u64,
        err: impl Into<String>,
        rollback_to_committed: bool,
    ) {
        let mask = self.take_in_flight_mask(Some(write_id));
        let superseded = self.superseded_completed_mask(write_id);
        self.rollback_failed_write_mask(mask & !superseded, rollback_to_committed, err.into());
    }

    pub fn finish_write_err(&mut self, err: impl Into<String>, rollback_to_committed: bool) {
        let mask = self.take_in_flight_mask(None);
        self.rollback_failed_write_mask(mask, rollback_to_committed, err.into());
    }

    fn rollback_failed_write_mask(&mut self, mask: u32, rollback_to_committed: bool, err: String) {
        if rollback_to_committed {
            let still_locked = self.locked_mask();
            let rollback_mask = mask & !still_locked;
            for dst in [&mut self.draft_streaming, &mut self.clean_streaming] {
                copy_unlocked_streaming_fields(dst, &self.committed_streaming, !rollback_mask);
                reconcile_coupled_streaming_fields(dst, still_locked);
            }
            copy_unlocked_policy_fields(
                &mut self.draft_policy,
                &self.committed_policy,
                !rollback_mask,
            );
        }
        self.submit_feedback = Some(Err(err));
    }

    /// 立即修改串流参数并生成下发命令（用于 Switch / Popover 下拉 / 重置按钮）。
    pub fn apply_streaming_immediate<F>(
        &mut self,
        mutate: F,
    ) -> Result<Option<ControlCommand>, String>
    where
        F: FnOnce(&mut StreamingSettings),
    {
        let mut candidate = self.draft_streaming.clone();
        mutate(&mut candidate);
        candidate.validate().map_err(|e| {
            let msg = e.to_string();
            self.validation_error = Some(msg.clone());
            msg
        })?;
        self.validation_error = None;
        let mut touched = diff_streaming_mask(&self.draft_streaming, &candidate)
            | std::mem::take(&mut self.debounced_mask);
        if touched & FIELD_GAME_COLOR_MODE != 0
            && candidate.game_color_mode == pico_ipc::control::ColorMode::None
        {
            touched |= FIELD_GAME_GAMMA_UI;
        }
        self.draft_streaming = candidate.clone();
        self.clean_streaming = candidate.clone();
        // 立即提交将涵盖此前尚未触发的防抖修改，避免过期防抖重发旧值
        self.pending_debounce_seq = None;
        let in_flight_overlap = (self.in_flight_mask_union() & touched) != 0;
        if self.draft_streaming == self.committed_streaming && !in_flight_overlap {
            self.staged_write_mask = 0;
            Ok(None)
        } else {
            self.staged_write_mask = touched;
            Ok(Some(ControlCommand::UpdateStreamingSettings(candidate)))
        }
    }

    /// 立即修改连接策略并生成下发命令。
    pub fn apply_policy_immediate<F>(&mut self, mutate: F) -> Option<ControlCommand>
    where
        F: FnOnce(&mut EditableConnectPolicy),
    {
        let before = self.draft_policy.clone();
        mutate(&mut self.draft_policy);
        let touched = diff_policy_mask(&before, &self.draft_policy);
        let in_flight_overlap = (self.in_flight_mask_union() & touched) != 0;
        if self.draft_policy == self.committed_policy && !in_flight_overlap {
            self.staged_write_mask = 0;
            None
        } else {
            self.staged_write_mask = touched;
            Some(self.draft_policy.to_command())
        }
    }

    /// 登记一次连续滑块/数值防抖下发，返回唯一防抖序号。
    pub fn schedule_debounced_streaming(&mut self) -> u64 {
        let newly_dirty = diff_streaming_mask(&self.clean_streaming, &self.draft_streaming);
        if newly_dirty != 0 {
            self.debounced_mask |= newly_dirty;
            self.clean_streaming = self.draft_streaming.clone();
        } else if self.debounced_mask == 0 {
            self.debounced_mask |=
                diff_streaming_mask(&self.committed_streaming, &self.draft_streaming);
        }
        self.next_debounce_seq = self.next_debounce_seq.saturating_add(1);
        let seq = self.next_debounce_seq;
        self.pending_debounce_seq = Some(seq);
        seq
    }

    /// 防抖定时器到期时调用：仅当 `seq` 仍为最新序号且相对已提交基线有变化（或与在途请求重叠）时才产出下发命令。
    pub fn consume_debounced_streaming(
        &mut self,
        seq: u64,
    ) -> Result<Option<ControlCommand>, String> {
        if self.pending_debounce_seq != Some(seq) {
            return Ok(None);
        }
        self.pending_debounce_seq = None;
        let touched = std::mem::take(&mut self.debounced_mask);
        self.draft_streaming.validate().map_err(|e| {
            let msg = e.to_string();
            self.validation_error = Some(msg.clone());
            msg
        })?;
        self.validation_error = None;
        let in_flight_overlap = (self.in_flight_mask_union() & touched) != 0;
        if self.draft_streaming == self.committed_streaming && !in_flight_overlap {
            self.staged_write_mask = 0;
            Ok(None)
        } else {
            self.staged_write_mask = touched;
            Ok(Some(ControlCommand::UpdateStreamingSettings(
                self.draft_streaming.clone(),
            )))
        }
    }

    /// 登记码率停止拖动 500ms 后的风险提示检查序号。
    pub fn schedule_bitrate_warning_check(&mut self) -> u64 {
        self.bitrate_warning_seq = self.bitrate_warning_seq.saturating_add(1);
        self.bitrate_warning_seq
    }

    /// 停止拖动 500ms 后触发：若仍为最新序号且首次进入高码率 `(推荐码率, 600]` 或超高码率 `> 600`，返回对应提示。
    pub fn evaluate_bitrate_warning_if_latest(&mut self, seq: u64) -> BitrateWarningOutcome {
        if self.bitrate_warning_seq != seq {
            return BitrateWarningOutcome::None;
        }
        let val = self.draft_streaming.active_game_bitrate_mbps();
        let rec = self.draft_streaming.game_resolution.default_bitrate_mbps();
        if val > MAX_VR_BITRATE_STANDARD_MBPS {
            if !self.warned_ultra_bitrate_session {
                self.warned_ultra_bitrate_session = true;
                return BitrateWarningOutcome::UltraBitrate { bitrate_mbps: val };
            }
        } else if val > rec && !self.warned_high_bitrate_session {
            self.warned_high_bitrate_session = true;
            return BitrateWarningOutcome::HighBitrate {
                bitrate_mbps: val,
                recommended_mbps: rec,
            };
        }
        BitrateWarningOutcome::None
    }

    pub fn set_desktop_sharpen_pct(&mut self, pct: u8) -> Result<f64, String> {
        let wire = sharpen_ui_pct_to_wire(pct).map_err(|e| e.to_string())?;
        self.draft_streaming.desktop_sharpen_pct = pct;
        self.clean_streaming.desktop_sharpen_pct = pct;
        self.debounced_mask |= FIELD_DESKTOP_SHARPEN;
        self.validation_error = None;
        Ok(wire)
    }

    pub fn set_desktop_mipmap_bias(&mut self, raw_bias: f64) -> Result<f64, String> {
        let clamped = clamp_desktop_mipmap_bias(raw_bias).map_err(|e| e.to_string())?;
        self.draft_streaming.desktop_mipmap_bias = clamped;
        self.clean_streaming.desktop_mipmap_bias = clamped;
        self.debounced_mask |= FIELD_DESKTOP_MIPMAP;
        self.validation_error = None;
        Ok(clamped)
    }

    pub fn set_active_game_bitrate_mbps(&mut self, raw_mbps: u16) -> u16 {
        let clamped = self.draft_streaming.set_active_game_bitrate_mbps(raw_mbps);
        self.clean_streaming.game_bitrate = self.draft_streaming.game_bitrate;
        self.debounced_mask |= FIELD_GAME_BITRATE;
        self.validation_error = None;
        clamped
    }

    pub fn set_game_sharpen_pct(&mut self, pct: u8) -> Result<f64, String> {
        let wire = sharpen_ui_pct_to_wire(pct).map_err(|e| e.to_string())?;
        self.draft_streaming.game_sharpen_pct = pct;
        self.clean_streaming.game_sharpen_pct = pct;
        self.debounced_mask |= FIELD_GAME_SHARPEN;
        self.validation_error = None;
        Ok(wire)
    }

    pub fn set_game_gamma_ui(&mut self, ui_gamma: f64, dp_vr: bool) -> Result<f64, String> {
        let wire = gamma_ui_to_wire(ui_gamma, dp_vr).map_err(|e| e.to_string())?;
        let normalized_ui = gamma_wire_to_ui(wire, dp_vr).map_err(|e| e.to_string())?;
        self.draft_streaming.game_gamma_ui = normalized_ui;
        self.clean_streaming.game_gamma_ui = normalized_ui;
        self.debounced_mask |= FIELD_GAME_GAMMA_UI;
        self.validation_error = None;
        Ok(wire)
    }

    pub fn set_controller_sensitivity_pct(&mut self, pct: u8) -> Result<u8, String> {
        let wire = controller_sensitivity_ui_to_wire(pct).map_err(|e| e.to_string())?;
        self.draft_streaming.game_controller_sensitivity_pct = pct;
        self.clean_streaming.game_controller_sensitivity_pct = pct;
        self.debounced_mask |= FIELD_GAME_SENSITIVITY;
        self.validation_error = None;
        Ok(wire)
    }

    pub fn set_audio_mic_volume_pct(&mut self, raw_pct: u8) -> u8 {
        let clamped = self.draft_streaming.set_audio_mic_volume_pct(raw_pct);
        self.clean_streaming.audio_mic_volume_pct = clamped;
        self.debounced_mask |= FIELD_AUDIO_MIC_VOLUME;
        self.validation_error = None;
        clamped
    }

    pub fn is_game_display_default(&self) -> bool {
        self.draft_streaming.is_game_display_default()
    }

    pub fn is_audio_default(&self) -> bool {
        self.draft_streaming.is_audio_default()
    }

    pub fn reset_game_display_defaults(&mut self) -> Result<Option<ControlCommand>, String> {
        self.apply_streaming_immediate(|s| s.reset_game_display_defaults())
    }

    pub fn reset_audio_defaults(&mut self) -> Result<Option<ControlCommand>, String> {
        self.apply_streaming_immediate(|s| s.reset_audio_defaults())
    }
}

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

/// 判断控制链路状态切换是否需要清除离线期间遗留的 `log_subscription_notice` 横幅。
/// 每次由未连接转为已连接时，握手 `ControlHandshake.initial_log_level` 已自动同步目标日志级别，
/// 因此应立即清除过期的离线提示横幅。
pub const fn should_clear_log_subscription_notice_on_reconnect(
    prev_connected: bool,
    next_connected: bool,
) -> bool {
    !prev_connected && next_connected
}
