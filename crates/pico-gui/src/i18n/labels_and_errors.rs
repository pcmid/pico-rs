use pico_ipc::control::{
    ActiveStreamingMode, AudioOutputMode, ColorMode, DiagnosticLogLevel, FaceTrackingPreset,
    ManualPeerEndpointError, OpenXrRuntimeChoice, UiLanguagePreference, UiLocale,
    VrCodecPreference, VrResolutionPreset,
};

use super::text_keys::{TextKey, tr};
use crate::agent_launcher::{AgentLaunchError, ENV_AGENT_BIN};
use crate::ipc_client::ControlClientError;
use crate::state::{
    ActiveHeadsetRisk, AgentNoticeKind, NavPage, PcNetworkKind, SettingsSubTab, StopAgentRiskInfo,
    SystemDiagSubTab,
};

// =============================================================================
// Enum & Domain Label Translators
// =============================================================================

pub const fn nav_page_title(locale: UiLocale, page: NavPage) -> &'static str {
    match locale {
        UiLocale::ZhCn => match page {
            NavPage::Device => "设备",
            NavPage::Settings => "设置",
            NavPage::Support => "帮助中心",
            NavPage::SystemDiag => "系统与诊断",
        },
        UiLocale::En => match page {
            NavPage::Device => "Device",
            NavPage::Settings => "Settings",
            NavPage::Support => "Help Center",
            NavPage::SystemDiag => "System & Diagnostics",
        },
    }
}

pub const fn settings_sub_tab_title(locale: UiLocale, tab: SettingsSubTab) -> &'static str {
    match locale {
        UiLocale::ZhCn => match tab {
            SettingsSubTab::DesktopDisplay => "桌面显示",
            SettingsSubTab::GameDisplay => "游戏显示",
            SettingsSubTab::Audio => "音频",
            SettingsSubTab::General => "通用",
            SettingsSubTab::Lab => "实验室",
        },
        UiLocale::En => match tab {
            SettingsSubTab::DesktopDisplay => "Desktop",
            SettingsSubTab::GameDisplay => "Game",
            SettingsSubTab::Audio => "Audio",
            SettingsSubTab::General => "General",
            SettingsSubTab::Lab => "Lab",
        },
    }
}

pub const fn system_diag_sub_tab_title(locale: UiLocale, tab: SystemDiagSubTab) -> &'static str {
    match locale {
        UiLocale::ZhCn => match tab {
            SystemDiagSubTab::ServiceHardware => "服务与硬件",
            SystemDiagSubTab::TrackingLink => "追踪与链路",
            SystemDiagSubTab::DiagnosticLogs => "诊断日志",
        },
        UiLocale::En => match tab {
            SystemDiagSubTab::ServiceHardware => "Service & Hardware",
            SystemDiagSubTab::TrackingLink => "Tracking & Link",
            SystemDiagSubTab::DiagnosticLogs => "Diagnostic Logs",
        },
    }
}

pub const fn log_level_label(locale: UiLocale, level: DiagnosticLogLevel) -> &'static str {
    match locale {
        UiLocale::ZhCn => match level {
            DiagnosticLogLevel::Error => "错误 (Error)",
            DiagnosticLogLevel::Warn => "警告 (Warn)",
            DiagnosticLogLevel::Info => "信息 (Info)",
            DiagnosticLogLevel::Debug => "调试 (Debug)",
            DiagnosticLogLevel::Trace => "跟踪 (Trace)",
        },
        UiLocale::En => match level {
            DiagnosticLogLevel::Error => "Error",
            DiagnosticLogLevel::Warn => "Warn",
            DiagnosticLogLevel::Info => "Info",
            DiagnosticLogLevel::Debug => "Debug",
            DiagnosticLogLevel::Trace => "Trace",
        },
    }
}

pub const fn vr_resolution_label(locale: UiLocale, preset: VrResolutionPreset) -> &'static str {
    match locale {
        UiLocale::ZhCn => match preset {
            VrResolutionPreset::Smooth => "流畅",
            VrResolutionPreset::Sd => "标清",
            VrResolutionPreset::Hd => "高清",
            VrResolutionPreset::Uhd => "超清",
            VrResolutionPreset::Ultra => "超高清",
            VrResolutionPreset::UltraPlus => "超高清+",
            VrResolutionPreset::Legend => "传奇",
            VrResolutionPreset::LegendPlus => "传奇+",
        },
        UiLocale::En => preset.label(),
    }
}

pub fn vr_resolution_gpu_subtitle(locale: UiLocale, preset: VrResolutionPreset) -> String {
    let gpu = preset.gpu_recommendation();
    match locale {
        UiLocale::ZhCn => format!("推荐 {gpu}"),
        UiLocale::En => format!("Recommended: {gpu}"),
    }
}

pub const fn color_mode_label(locale: UiLocale, mode: ColorMode) -> &'static str {
    match locale {
        UiLocale::ZhCn => match mode {
            ColorMode::None => "关闭",
            ColorMode::Default => "自然",
            ColorMode::Rec2020 => "生动",
            ColorMode::Hsv14 => "鲜艳",
        },
        UiLocale::En => match mode {
            ColorMode::None => "Off",
            ColorMode::Default => "Natural",
            ColorMode::Rec2020 => "Vivid",
            ColorMode::Hsv14 => "Vibrant",
        },
    }
}

pub const fn face_tracking_label(locale: UiLocale, preset: FaceTrackingPreset) -> &'static str {
    match locale {
        UiLocale::ZhCn => match preset {
            FaceTrackingPreset::Off => "关闭",
            FaceTrackingPreset::FaceOnly => "面部追踪（FT）",
            FaceTrackingPreset::HybridFtLipsync => "混合驱动（FT + Lipsync）",
            FaceTrackingPreset::VrcftCompat => "混合VRCFT模式",
        },
        UiLocale::En => match preset {
            FaceTrackingPreset::Off => "Off",
            FaceTrackingPreset::FaceOnly => "Face Tracking (FT)",
            FaceTrackingPreset::HybridFtLipsync => "Hybrid (FT + Lipsync)",
            FaceTrackingPreset::VrcftCompat => "Hybrid VRCFT Mode",
        },
    }
}

pub const fn face_tracking_subtitle(
    locale: UiLocale,
    preset: FaceTrackingPreset,
) -> Option<&'static str> {
    match locale {
        UiLocale::ZhCn => match preset {
            FaceTrackingPreset::HybridFtLipsync => {
                Some("面部追踪叠加语音口型驱动（语音口型待真机验证）")
            }
            FaceTrackingPreset::VrcftCompat => Some("兼容第三方 VRCFT 协议转发"),
            _ => None,
        },
        UiLocale::En => match preset {
            FaceTrackingPreset::HybridFtLipsync => Some(
                "Face tracking plus audio lipsync (audio lipsync pending hardware verification)",
            ),
            FaceTrackingPreset::VrcftCompat => Some("Compatible with third-party VRCFT forwarding"),
            _ => None,
        },
    }
}

pub const fn runtime_choice_label(locale: UiLocale, choice: OpenXrRuntimeChoice) -> &'static str {
    match choice {
        OpenXrRuntimeChoice::SteamXr => match locale {
            UiLocale::ZhCn => "外部 SteamVR（停用 PICO XR）",
            UiLocale::En => "External SteamVR (Disable PICO XR)",
        },
        OpenXrRuntimeChoice::OpenXr => "PICO XR",
    }
}

pub const fn audio_output_label(locale: UiLocale, mode: AudioOutputMode) -> &'static str {
    match locale {
        UiLocale::ZhCn => match mode {
            AudioOutputMode::Hmd => "仅头戴发声",
            AudioOutputMode::Pc => "仅电脑发声",
            AudioOutputMode::Both => "头戴和电脑同时发声",
        },
        UiLocale::En => match mode {
            AudioOutputMode::Hmd => "Headset Only",
            AudioOutputMode::Pc => "PC Only",
            AudioOutputMode::Both => "Headset & PC",
        },
    }
}

pub const fn active_streaming_mode_label(
    locale: UiLocale,
    mode: ActiveStreamingMode,
) -> &'static str {
    match locale {
        UiLocale::ZhCn => match mode {
            ActiveStreamingMode::Idle => "空闲未串流",
            ActiveStreamingMode::Desktop => "桌面串流",
            ActiveStreamingMode::VrStereo => "VR 双目串流",
        },
        UiLocale::En => match mode {
            ActiveStreamingMode::Idle => "Idle",
            ActiveStreamingMode::Desktop => "Desktop Streaming",
            ActiveStreamingMode::VrStereo => "VR Stereo Streaming",
        },
    }
}

/// Language option label in the `Settings -> General -> Language` selector.
/// Note: `"简体中文"` intentionally uses its native script even in English mode so users
/// can always recognize and switch back to Chinese.
pub const fn language_pref_label(locale: UiLocale, pref: UiLanguagePreference) -> &'static str {
    match pref {
        UiLanguagePreference::Auto => match locale {
            UiLocale::ZhCn => "跟随系统",
            UiLocale::En => "Follow System",
        },
        UiLanguagePreference::ZhCn => "简体中文",
        UiLanguagePreference::En => "English",
    }
}

pub const fn pc_network_mode_label(locale: UiLocale, kind: PcNetworkKind) -> &'static str {
    match (locale, kind) {
        (UiLocale::ZhCn, PcNetworkKind::Wired) => "有线",
        (UiLocale::ZhCn, PcNetworkKind::Wireless) => "无线",
        (UiLocale::En, PcNetworkKind::Wired) => "Wired",
        (UiLocale::En, PcNetworkKind::Wireless) => "Wireless",
        (_, PcNetworkKind::Unknown) => "N/A",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VrCodecDisabledReason {
    GpuUnsupported(VrCodecPreference),
    Av1PipelineNotIntegrated,
    VulkanVideoBackendUnavailable,
    CapabilitiesPendingOrUnavailable,
}

pub const fn vr_codec_disabled_reason_detail(
    locale: UiLocale,
    reason: VrCodecDisabledReason,
) -> &'static str {
    match locale {
        UiLocale::ZhCn => match reason {
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Avc) => {
                "当前 GPU 未探测到 H.264 硬件编码能力"
            }
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Hevc) => {
                "当前 GPU 未探测到 HEVC (H.265) 硬件编码能力"
            }
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Hevc10Bit) => {
                "当前 GPU 不支持 HEVC 10-bit 硬件编码"
            }
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Av1) => {
                "当前 GPU 不支持 AV1 硬件编码"
            }
            VrCodecDisabledReason::Av1PipelineNotIntegrated => {
                "当前 Linux Vulkan Video 编码管线暂未接入 AV1"
            }
            VrCodecDisabledReason::VulkanVideoBackendUnavailable => {
                "当前显卡驱动未提供 Vulkan Video 硬件编码支持"
            }
            VrCodecDisabledReason::CapabilitiesPendingOrUnavailable => {
                "正在探测显卡编码能力或未检测到 Vulkan Video 硬件编码"
            }
        },
        UiLocale::En => match reason {
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Avc) => {
                "Current GPU does not report H.264 hardware encoding support"
            }
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Hevc) => {
                "Current GPU does not report HEVC (H.265) hardware encoding support"
            }
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Hevc10Bit) => {
                "Current GPU does not support HEVC 10-bit hardware encoding"
            }
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Av1) => {
                "Current GPU does not support AV1 hardware encoding"
            }
            VrCodecDisabledReason::Av1PipelineNotIntegrated => {
                "AV1 is not yet integrated into the Linux Vulkan Video encoding pipeline"
            }
            VrCodecDisabledReason::VulkanVideoBackendUnavailable => {
                "Current graphics driver does not expose Vulkan Video hardware encoding"
            }
            VrCodecDisabledReason::CapabilitiesPendingOrUnavailable => {
                "Probing GPU encoding capabilities or no Vulkan Video hardware encoder detected"
            }
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityMissingReason {
    ClipboardSync,
    AudioPipeline,
    HostInputCapture,
}

pub const fn capability_disabled_reason(
    locale: UiLocale,
    kind: CapabilityMissingReason,
) -> &'static str {
    match locale {
        UiLocale::ZhCn => match kind {
            CapabilityMissingReason::ClipboardSync => "当前 Wayland 合成器未提供剪贴板同步协议",
            CapabilityMissingReason::AudioPipeline => "当前系统未探测到 PipeWire 音频服务",
            CapabilityMissingReason::HostInputCapture => {
                "无 /dev/input/event* 读取权限：请将当前用户加入 input 组（如 sudo usermod -aG input $USER）并重新登录后启用"
            }
        },
        UiLocale::En => match kind {
            CapabilityMissingReason::ClipboardSync => {
                "Current Wayland compositor does not expose a clipboard sync protocol"
            }
            CapabilityMissingReason::AudioPipeline => {
                "PipeWire audio service not detected on this system"
            }
            CapabilityMissingReason::HostInputCapture => {
                "No /dev/input/event* read permission: add your user to the input group (e.g. sudo usermod -aG input $USER) and log back in to enable"
            }
        },
    }
}

pub const fn agent_notice_message(locale: UiLocale, kind: AgentNoticeKind) -> &'static str {
    match kind {
        AgentNoticeKind::StoppedGracefully => tr(locale, TextKey::AgentStoppedGracefullyNotice),
    }
}

pub fn agent_launch_error_message(locale: UiLocale, err: &AgentLaunchError) -> String {
    match locale {
        UiLocale::ZhCn => match err {
            AgentLaunchError::OverrideNotFound { path } => format!(
                "找不到环境变量 {ENV_AGENT_BIN} 指定的后台服务程序（{}），请检查路径是否正确。",
                path.display()
            ),
            AgentLaunchError::NotRegularFile { path } => format!(
                "后台服务程序路径无效（{} 不是可执行文件），请检查配置。",
                path.display()
            ),
            AgentLaunchError::PermissionDenied { path } => format!(
                "后台服务程序缺少执行权限（{}），请赋予可执行权限后重试。",
                path.display()
            ),
            AgentLaunchError::BinaryNotFound => {
                "未找到后台服务程序 pico-agent（已依次检查控制面板同目录与系统 PATH），请确认已正确安装。"
                    .to_owned()
            }
            AgentLaunchError::SpawnFailed { kind, os_code, .. } => match (kind, os_code) {
                (std::io::ErrorKind::NotFound, _) => {
                    "未能启动后台服务：可执行文件或脚本解释器不存在。".to_owned()
                }
                (std::io::ErrorKind::PermissionDenied, _) => {
                    "未能启动后台服务：缺少执行该程序的权限。".to_owned()
                }
                (_, Some(code)) if *code == libc::ENOEXEC => {
                    "未能启动后台服务：目标文件不是有效的可执行程序格式。".to_owned()
                }
                (_, Some(code)) => {
                    format!("启动后台服务进程失败（系统错误码 {code}），请检查运行环境后重试。")
                }
                _ => "启动后台服务进程失败，请检查运行环境后重试。".to_owned(),
            },
            AgentLaunchError::ExitedEarly {
                code: Some(code), ..
            } => format!(
                "后台服务启动后提前退出（退出码 {code}），未能建立控制连接，请检查运行目录权限或日志后重试。"
            ),
            AgentLaunchError::ExitedEarly {
                signal: Some(sig), ..
            } => format!("后台服务启动后被信号中断（信号 {sig}），未能建立控制连接，请重试。"),
            AgentLaunchError::ExitedEarly { .. } => {
                "后台服务启动后提前退出，未能建立控制连接，请重试。".to_owned()
            }
            AgentLaunchError::StartupTimeout { timeout } => format!(
                "后台服务启动超时（等待 {} 秒仍未建立控制连接），请检查运行环境后重试。",
                timeout.as_secs().max(1)
            ),
        },
        UiLocale::En => match err {
            AgentLaunchError::OverrideNotFound { path } => format!(
                "Background daemon binary specified by {ENV_AGENT_BIN} was not found ({}). Check the path and retry.",
                path.display()
            ),
            AgentLaunchError::NotRegularFile { path } => format!(
                "Background daemon path is invalid ({} is not a regular executable file).",
                path.display()
            ),
            AgentLaunchError::PermissionDenied { path } => format!(
                "Background daemon binary lacks execute permission ({}). Grant execute permission and retry.",
                path.display()
            ),
            AgentLaunchError::BinaryNotFound => {
                "Could not find pico-agent binary (checked next to pico-gui and in system PATH). Verify installation."
                    .to_owned()
            }
            AgentLaunchError::SpawnFailed { kind, os_code, .. } => match (kind, os_code) {
                (std::io::ErrorKind::NotFound, _) => {
                    "Failed to start background service: executable or interpreter not found."
                        .to_owned()
                }
                (std::io::ErrorKind::PermissionDenied, _) => {
                    "Failed to start background service: execute permission denied.".to_owned()
                }
                (_, Some(code)) if *code == libc::ENOEXEC => {
                    "Failed to start background service: target file is not a valid executable format."
                        .to_owned()
                }
                (_, Some(code)) => {
                    format!(
                        "Failed to start background service process (OS error {code}). Check environment and retry."
                    )
                }
                _ => "Failed to start background service process. Check environment and retry."
                    .to_owned(),
            },
            AgentLaunchError::ExitedEarly {
                code: Some(code), ..
            } => format!(
                "Background service exited early (exit code {code}) before the control socket became ready. Check runtime directory permissions or logs."
            ),
            AgentLaunchError::ExitedEarly {
                signal: Some(sig), ..
            } => format!(
                "Background service was terminated by signal {sig} before the control socket became ready."
            ),
            AgentLaunchError::ExitedEarly { .. } => {
                "Background service exited early before establishing the control connection."
                    .to_owned()
            }
            AgentLaunchError::StartupTimeout { timeout } => format!(
                "Background service startup timed out after {}s without opening the control socket.",
                timeout.as_secs().max(1)
            ),
        },
    }
}

pub fn localize_openxr_error_detail(locale: UiLocale, raw: &str) -> String {
    let mut stripped = raw.trim();
    loop {
        if let Some(rest) = stripped.strip_prefix("后台拒绝请求：") {
            stripped = rest.trim_start();
        } else if let Some(rest) = stripped.strip_prefix("Server rejected request: ") {
            stripped = rest.trim_start();
        } else if let Some(rest) =
            stripped.strip_prefix("failed to switch OpenXR runtime and rolled back: ")
        {
            stripped = rest.trim_start();
        } else {
            break;
        }
    }

    match locale {
        UiLocale::ZhCn => {
            if matches!(
                stripped,
                "OpenXR runtime validation failed: SteamVR OpenXR manifest path is not configured"
                    | "OpenXR runtime validation failed: SteamVR OpenXR runtime not detected and no previous active_runtime.json available to restore"
                    | "OpenXR runtime validation failed: SteamVR OpenXR runtime not detected"
            ) {
                return "本机未检测到已安装的 SteamVR 运行时，也无可还原的旧版系统 OpenXR 配置"
                    .to_owned();
            }
            if let Some(path) = stripped.strip_prefix(
                "OpenXR runtime validation failed: SteamVR OpenXR manifest does not exist: ",
            ) {
                return format!("未找到 SteamVR OpenXR 清单文件：{path}");
            }
            if let Some(path) = stripped.strip_prefix(
                "OpenXR runtime validation failed: OpenXR shared library does not exist: ",
            ) {
                return format!("未找到 OpenXR 运行时动态库文件：{path}");
            }
            if let Some(rest) = stripped
                .strip_prefix("OpenXR runtime validation failed: manifest library_path mismatch: ")
            {
                if let Some(after_exp) = rest.strip_prefix("expected ")
                    && let Some((exp, got)) = after_exp.split_once(", got ")
                {
                    return format!("OpenXR 清单动态库路径不匹配（期望 {exp}，实际为 {got}）");
                }
                return format!("OpenXR 清单动态库路径不匹配：{rest}");
            }
            if stripped == "OpenXR runtime validation failed: file_format_version must not be empty"
            {
                return "OpenXR 清单缺少 file_format_version 版本号字段".to_owned();
            }
            if let Some(dir) = stripped.strip_prefix(
                "OpenXR runtime validation failed: OpenVR openvrpaths.vrpath validation failed for xrizer directory: ",
            ) {
                return format!("OpenVR xrizer 路径配置（openvrpaths.vrpath）校验未通过：{dir}");
            }
            if let Some(rest) = stripped.strip_prefix("OpenXR runtime validation failed: ") {
                return format!("OpenXR 运行时校验未通过：{rest}");
            }
            if let Some(rest) = stripped.strip_prefix("OpenXR manifest JSON validation failed: ") {
                return format!("OpenXR 清单 JSON 格式无效：{rest}");
            }
            if let Some(rest) = stripped.strip_prefix("OpenXR runtime I/O error: ") {
                return format!("读写 OpenXR 运行时配置失败：{rest}");
            }
            raw.to_owned()
        }
        UiLocale::En => {
            if matches!(
                stripped,
                "OpenXR runtime validation failed: SteamVR OpenXR manifest path is not configured"
                    | "OpenXR runtime validation failed: SteamVR OpenXR runtime not detected and no previous active_runtime.json available to restore"
                    | "OpenXR runtime validation failed: SteamVR OpenXR runtime not detected"
            ) {
                return "SteamVR OpenXR runtime is not detected on this system, and no previous OpenXR runtime configuration is available to restore"
                    .to_owned();
            }
            stripped.to_owned()
        }
    }
}

pub fn control_client_error_message(locale: UiLocale, err: &ControlClientError) -> String {
    match locale {
        UiLocale::ZhCn => match err {
            ControlClientError::Offline => "后台守护进程当前离线，请等待自动重连后再试".to_owned(),
            ControlClientError::Disconnected => "控制连接已断开，请求未完成".to_owned(),
            ControlClientError::Detached => "控制面板正在退出，已取消请求".to_owned(),
            ControlClientError::ServerRejected(msg) => {
                let trimmed = msg.trim_start();
                if trimmed.starts_with("OpenXR ")
                    || trimmed.starts_with("failed to switch OpenXR runtime and rolled back: ")
                {
                    localize_openxr_error_detail(UiLocale::ZhCn, trimmed)
                } else {
                    format!("后台拒绝请求：{msg}")
                }
            }
            ControlClientError::Transport(msg) => format!("编码或通信错误：{msg}"),
        },
        UiLocale::En => err.to_string(),
    }
}

pub fn manual_peer_error_message(locale: UiLocale, err: &ManualPeerEndpointError) -> String {
    match locale {
        UiLocale::ZhCn => match err {
            ManualPeerEndpointError::Empty => {
                "请输入头显的局域网 IPv4 地址（例如 192.168.1.50 或 192.168.1.50:29345）".to_owned()
            }
            ManualPeerEndpointError::Ipv6OrExtraColon => {
                "仅支持 IPv4 地址（暂不支持 IPv6 或多余冒号）".to_owned()
            }
            ManualPeerEndpointError::InvalidIpv4(raw) => format!("无效的 IPv4 地址：{raw}"),
            ManualPeerEndpointError::EmptyPort => "端口不能为空，有效范围为 1..=65535".to_owned(),
            ManualPeerEndpointError::InvalidPortFormat(raw) => {
                format!("端口格式非法：{raw}（须为 1..=65535 的整数）")
            }
            ManualPeerEndpointError::PortOutOfRange(raw) => {
                format!("端口超出范围：{raw}（有效范围为 1..=65535）")
            }
            ManualPeerEndpointError::ZeroPort => "端口不能为 0，有效范围为 1..=65535".to_owned(),
        },
        UiLocale::En => err.to_string(),
    }
}

pub fn stop_agent_risk_lines(locale: UiLocale, risk: &StopAgentRiskInfo) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(headset) = &risk.active_headset {
        let label = match (locale, headset) {
            (UiLocale::ZhCn, ActiveHeadsetRisk::Authorized { hmd_name, peer_ip }) => {
                format!("{hmd_name}（{peer_ip}）")
            }
            (UiLocale::En, ActiveHeadsetRisk::Authorized { hmd_name, peer_ip }) => {
                format!("{hmd_name} ({peer_ip})")
            }
            (UiLocale::ZhCn, ActiveHeadsetRisk::AwaitingWirelessConfirm { hmd_name, peer_ip }) => {
                format!("{hmd_name}（{peer_ip}，等待无线确认）")
            }
            (UiLocale::En, ActiveHeadsetRisk::AwaitingWirelessConfirm { hmd_name, peer_ip }) => {
                format!("{hmd_name} ({peer_ip}, awaiting wireless confirmation)")
            }
            (UiLocale::ZhCn, ActiveHeadsetRisk::HandshakingCh0) => {
                "正在建立通道的头显设备".to_owned()
            }
            (UiLocale::En, ActiveHeadsetRisk::HandshakingCh0) => {
                "headset establishing control channel".to_owned()
            }
            (UiLocale::ZhCn, ActiveHeadsetRisk::ActiveStreamingSession) => {
                "当前正在进行的串流会话".to_owned()
            }
            (UiLocale::En, ActiveHeadsetRisk::ActiveStreamingSession) => {
                "active streaming session".to_owned()
            }
        };
        match locale {
            UiLocale::ZhCn => lines.push(format!(
                "当前存在活跃头显连接：{label}，继续操作将立即中断当前串流或连接。"
            )),
            UiLocale::En => lines.push(format!(
                "Active headset connection: {label}. Continuing will immediately interrupt the session."
            )),
        }
    }
    if risk.active_openxr_sessions > 0 {
        match locale {
            UiLocale::ZhCn => lines.push(format!(
                "当前有 {} 个活跃 OpenXR 会话，继续操作将导致正在运行的 VR 应用断开。",
                risk.active_openxr_sessions
            )),
            UiLocale::En => lines.push(format!(
                "{} active OpenXR session(s) detected. Continuing will disconnect running VR applications.",
                risk.active_openxr_sessions
            )),
        }
    }
    lines
}
