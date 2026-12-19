use std::ffi::CStr;
use std::net::Ipv4Addr;
use std::path::Path;

use pico_ipc::control::{
    ConnectionStateView, ControlCommand, DaemonStateView, DiscoveredHeadsetView, HostCapabilities,
    PendingConfirmView, StreamingTelemetryView, UiLocale, VideoCodecCapability,
    VideoEncoderBackendKind, VrCodecPreference, parse_manual_peer_endpoint_typed,
};
use pico_ipc::time::MonotonicNs;

use super::WIRELESS_CONFIRM_TOTAL_MS;
use crate::i18n::{self, CapabilityMissingReason, TextKey, tr};
use crate::ipc_client::{ControlLinkStatus, StateSnapshotEnvelope};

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
