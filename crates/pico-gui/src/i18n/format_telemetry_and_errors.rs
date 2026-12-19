use pico_ipc::control::{ActiveStreamingMode, DiagnosticLogLevel, UiLocale};

use super::labels_and_errors::active_streaming_mode_label;
use super::text_keys::{TextKey, tr};
use crate::state::log_level_short;

pub fn format_gpu_summary(locale: UiLocale, gpu_display: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("显卡：{gpu_display}"),
        UiLocale::En => format!("GPU: {gpu_display}"),
    }
}

pub fn format_drm_lease_available(locale: UiLocale, count: u32) -> String {
    match locale {
        UiLocale::ZhCn => format!("可用（可租用接口 {count} 个）"),
        UiLocale::En => format!("Available ({count} leasable connector(s))"),
    }
}

pub fn format_tracking_live_badge(locale: UiLocale, count: u64) -> String {
    match locale {
        UiLocale::ZhCn => format!("实时遥测中 · 累计 {count} 帧"),
        UiLocale::En => format!("Live Telemetry · {count} frames"),
    }
}

pub fn format_stream_card_subtitle(
    locale: UiLocale,
    service_online: bool,
    mode: ActiveStreamingMode,
    endpoint: Option<&str>,
) -> String {
    let mode_text = active_streaming_mode_label(locale, mode);
    let tail = if service_online {
        endpoint.unwrap_or("--")
    } else {
        tr(locale, TextKey::AgentOffline)
    };
    match locale {
        UiLocale::ZhCn => format!("模式：{mode_text} · {tail}"),
        UiLocale::En => format!("Mode: {mode_text} · {tail}"),
    }
}

pub fn format_resolution_coded(locale: UiLocale, w: u32, h: u32, cw: u32, ch: u32) -> String {
    match locale {
        UiLocale::ZhCn => format!("{w}×{h}（编码 {cw}×{ch}）"),
        UiLocale::En => format!("{w}x{h} (coded {cw}x{ch})"),
    }
}

pub fn format_target_pushed_frames(locale: UiLocale, target_br: &str, frames: u64) -> String {
    match locale {
        UiLocale::ZhCn => format!("目标 {target_br} · 已推 {frames} 帧"),
        UiLocale::En => format!("Target {target_br} · {frames} frames sent"),
    }
}

pub fn format_wifi_signal_strength(locale: UiLocale, rssi_dbm: i32) -> String {
    let quality = match (locale, rssi_dbm) {
        (UiLocale::ZhCn, -55..=0) => "极佳",
        (UiLocale::ZhCn, -67..=-56) => "良好",
        (UiLocale::ZhCn, -78..=-68) => "一般",
        (UiLocale::ZhCn, _) => "较弱",
        (UiLocale::En, -55..=0) => "Excellent",
        (UiLocale::En, -67..=-56) => "Good",
        (UiLocale::En, -78..=-68) => "Fair",
        (UiLocale::En, _) => "Weak",
    };
    format!("{rssi_dbm} dBm · {quality}")
}

pub fn format_stream_fps_summary(
    locale: UiLocale,
    push_fps: f32,
    target_fps: u32,
    hmd_reported_fps: u32,
    push_bitrate: &str,
) -> String {
    let fps_part = if target_fps > 0 {
        format!("{push_fps:.1} / {target_fps} fps")
    } else {
        format!("{push_fps:.1} fps")
    };
    if hmd_reported_fps > 0 {
        match locale {
            UiLocale::ZhCn => format!("{fps_part} · 头显 {hmd_reported_fps} fps · {push_bitrate}"),
            UiLocale::En => format!("{fps_part} · HMD {hmd_reported_fps} fps · {push_bitrate}"),
        }
    } else {
        format!("{fps_part} · {push_bitrate}")
    }
}

pub fn format_desktop_fps_badge(
    locale: UiLocale,
    push_fps: f32,
    target_fps: u32,
    hmd_reported_fps: u32,
) -> String {
    let base = if target_fps > 0 {
        match locale {
            UiLocale::ZhCn => format!("推送 {push_fps:.1} / 目标 {target_fps} fps"),
            UiLocale::En => format!("Push {push_fps:.1} / Target {target_fps} fps"),
        }
    } else {
        match locale {
            UiLocale::ZhCn => format!("推送 {push_fps:.1} fps"),
            UiLocale::En => format!("Push {push_fps:.1} fps"),
        }
    };
    if hmd_reported_fps > 0 {
        match locale {
            UiLocale::ZhCn => format!("{base} · 头显 {hmd_reported_fps} fps"),
            UiLocale::En => format!("{base} · HMD {hmd_reported_fps} fps"),
        }
    } else {
        base
    }
}

pub fn format_udp_probe_stats(locale: UiLocale, rtt_ms: f64, loss_pct: f32) -> String {
    match locale {
        UiLocale::ZhCn => format!("{rtt_ms:.2} ms · 丢包 {loss_pct:.1}%"),
        UiLocale::En => format!("{rtt_ms:.2} ms · loss {loss_pct:.1}%"),
    }
}

pub fn format_abr_status_summary(
    locale: UiLocale,
    enabled: bool,
    abr_active: bool,
    qos_ratio: f64,
) -> String {
    if !enabled {
        return tr(locale, TextKey::AbrStatusDisabled).to_owned();
    }
    if abr_active {
        if qos_ratio.is_finite() && qos_ratio > 0.0 {
            let qos_pct = (qos_ratio * 100.0).clamp(0.0, 999.0);
            return match locale {
                UiLocale::ZhCn => format!("调节中 · QoS {qos_pct:.0}%"),
                UiLocale::En => format!("Active · QoS {qos_pct:.0}%"),
            };
        }
        return tr(locale, TextKey::AbrStatusActive).to_owned();
    }
    tr(locale, TextKey::AbrStatusStandby).to_owned()
}

pub fn format_tracking_card_subtitle(
    locale: UiLocale,
    openxr_sessions: u32,
    session_gen: u64,
) -> String {
    match locale {
        UiLocale::ZhCn => format!("活跃 OpenXR 会话：{openxr_sessions} · 追踪世代 #{session_gen}"),
        UiLocale::En => {
            format!("Active OpenXR sessions: {openxr_sessions} · Tracking gen #{session_gen}")
        }
    }
}

pub fn format_hmd_pose_title(locale: UiLocale, bat_text: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("头显 6DoF 位姿（电量 {bat_text}）"),
        UiLocale::En => format!("Headset 6DoF Pose (Battery {bat_text})"),
    }
}

pub fn format_pose_position(locale: UiLocale, x: f32, y: f32, z: f32) -> String {
    match locale {
        UiLocale::ZhCn => format!("位置: ({x:+.3}, {y:+.3}, {z:+.3}) m"),
        UiLocale::En => format!("Position: ({x:+.3}, {y:+.3}, {z:+.3}) m"),
    }
}

pub fn format_pose_orientation(locale: UiLocale, x: f32, y: f32, z: f32, w: f32) -> String {
    match locale {
        UiLocale::ZhCn => format!("四元数: ({x:+.3}, {y:+.3}, {z:+.3}, {w:+.3})"),
        UiLocale::En => format!("Quaternion: ({x:+.3}, {y:+.3}, {z:+.3}, {w:+.3})"),
    }
}

pub fn format_logs_sub_badge(locale: UiLocale, level: DiagnosticLogLevel) -> String {
    let short = log_level_short(level);
    match locale {
        UiLocale::ZhCn => format!("当前订阅级别：{short}"),
        UiLocale::En => format!("Subscribed level: {short}"),
    }
}

pub fn format_logs_drop_banner_body(
    locale: UiLocale,
    total: u64,
    server: u64,
    client: u64,
) -> String {
    match locale {
        UiLocale::ZhCn => format!(
            "累计丢弃 {total} 条低优先级日志（服务端 {server} 条，面板队列 {client} 条），控制状态与命令响应未受影响。"
        ),
        UiLocale::En => format!(
            "Dropped {total} low-priority logs ({server} server-side, {client} UI queue). Control state and commands were not affected."
        ),
    }
}

pub fn format_logs_count_hint(locale: UiLocale, matched: usize, total: usize) -> String {
    match locale {
        UiLocale::ZhCn => format!("匹配 {matched} / 已缓冲 {total} 条（离开此页自动恢复 Warn）"),
        UiLocale::En => {
            format!("Showing {matched} / {total} buffered (resets to Warn when leaving this view)")
        }
    }
}

pub fn format_discovered_headset_fallback(locale: UiLocale, sid: &str) -> String {
    match (locale, sid.is_empty()) {
        (UiLocale::ZhCn, true) => "PICO 头显".to_owned(),
        (UiLocale::ZhCn, false) => format!("PICO 头显 ({sid})"),
        (UiLocale::En, true) => "PICO Headset".to_owned(),
        (UiLocale::En, false) => format!("PICO Headset ({sid})"),
    }
}

pub fn format_log_level_switch_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("切换后台日志订阅级别失败：{err}"),
        UiLocale::En => format!("Failed to switch daemon log level: {err}"),
    }
}

pub fn format_policy_update_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("更新连接策略失败：{err}"),
        UiLocale::En => format!("Failed to update connection policy: {err}"),
    }
}

pub fn format_settings_apply_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("应用设置失败：{err}"),
        UiLocale::En => format!("Failed to apply settings: {err}"),
    }
}

pub fn format_settings_validation_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("参数校验未通过：{err}"),
        UiLocale::En => format!("Settings validation failed: {err}"),
    }
}

pub fn format_vst_param_invalid(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("VST 参数无效：{err}"),
        UiLocale::En => format!("Invalid VST chroma parameter: {err}"),
    }
}

pub fn format_save_tray_pref_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("保存本地托盘偏好失败：{err}"),
        UiLocale::En => format!("Failed to save local tray preference: {err}"),
    }
}

pub fn format_save_language_pref_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("保存界面语言偏好失败：{err}"),
        UiLocale::En => format!("Failed to save UI language preference: {err}"),
    }
}

pub fn format_stop_agent_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("停止后台服务失败：{err}"),
        UiLocale::En => format!("Failed to stop background service: {err}"),
    }
}

pub fn format_manual_probe_sent(locale: UiLocale, target: &str) -> String {
    match locale {
        UiLocale::ZhCn => {
            format!("已向 {target} 发起探测连接，请留意头显端响应或无线确认弹窗。")
        }
        UiLocale::En => {
            format!(
                "Probe sent to {target}. Check your headset or the wireless confirmation dialog."
            )
        }
    }
}

pub fn format_manual_probe_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("发起探测连接失败：{err}"),
        UiLocale::En => format!("Failed to probe headset: {err}"),
    }
}

pub fn format_disconnect_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("断开连接失败：{err}"),
        UiLocale::En => format!("Failed to disconnect: {err}"),
    }
}

pub fn format_wireless_confirm_action_err(locale: UiLocale, accept: bool, err: &str) -> String {
    match (locale, accept) {
        (UiLocale::ZhCn, true) => format!("同意连接失败：{err}"),
        (UiLocale::ZhCn, false) => format!("拒绝连接失败：{err}"),
        (UiLocale::En, true) => format!("Failed to accept connection: {err}"),
        (UiLocale::En, false) => format!("Failed to reject connection: {err}"),
    }
}

pub fn format_docs_dir_opened_toast(locale: UiLocale, path: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("已调用系统文件管理器打开文档目录：{path}"),
        UiLocale::En => format!("Opened docs folder in file manager: {path}"),
    }
}

pub fn format_docs_dir_open_err_toast(locale: UiLocale, path: &str, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("打开本地文档目录失败（{path}）：{err}"),
        UiLocale::En => format!("Failed to open docs folder ({path}): {err}"),
    }
}

pub fn format_log_exported_toast(locale: UiLocale, path: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("本地诊断日志已导出至：{path}"),
        UiLocale::En => format!("Diagnostic logs exported to: {path}"),
    }
}

pub fn format_log_export_err_toast(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("日志导出失败：{err}"),
        UiLocale::En => format!("Failed to export logs: {err}"),
    }
}

pub fn format_monotonic_baseline_aligned_notice(locale: UiLocale, delta_text: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("单调基线已对齐（开机差 {delta_text}）"),
        UiLocale::En => format!("Monotonic baseline aligned (Δ {delta_text})"),
    }
}

pub fn format_host_input_backend_name(locale: UiLocale, raw_backend_name: &str) -> String {
    let lower = raw_backend_name.trim().to_ascii_lowercase();
    if lower.contains("evdev") || lower.contains("/dev/input") {
        return match locale {
            UiLocale::ZhCn => "Linux evdev (/dev/input)".to_owned(),
            UiLocale::En => "Linux evdev (/dev/input)".to_owned(),
        };
    }
    match locale {
        UiLocale::ZhCn => "自定义输入捕获".to_owned(),
        UiLocale::En => "Custom Input Capture".to_owned(),
    }
}

pub fn format_host_input_backend_value(
    locale: UiLocale,
    backend_name: Option<&str>,
    supported: bool,
) -> String {
    if let Some(raw) = backend_name.map(str::trim).filter(|s| !s.is_empty()) {
        return format_host_input_backend_name(locale, raw);
    }
    if supported {
        tr(locale, TextKey::HostInputBackendPending).to_owned()
    } else {
        tr(locale, TextKey::HostInputBackendNoPermission).to_owned()
    }
}

pub fn format_virtual_display_backend_value(
    locale: UiLocale,
    backend_name: Option<&str>,
    screencast_virtual: bool,
    compositor_ipc: bool,
) -> String {
    if let Some(raw) = backend_name {
        let lower = raw.to_ascii_lowercase();
        if lower.contains("portal") || lower.contains("screencast") {
            return match locale {
                UiLocale::ZhCn => "桌面门户虚拟屏幕".to_owned(),
                UiLocale::En => "Desktop Portal Virtual Screen".to_owned(),
            };
        }
        if lower.contains("headless") || lower.contains("ipc") {
            return match locale {
                UiLocale::ZhCn => "桌面合成器原生虚拟输出".to_owned(),
                UiLocale::En => "Compositor Native Virtual Output".to_owned(),
            };
        }
        return match locale {
            UiLocale::ZhCn => "标准虚拟输出提供者".to_owned(),
            UiLocale::En => "Standard Virtual Output Provider".to_owned(),
        };
    }
    if screencast_virtual {
        return match locale {
            UiLocale::ZhCn => "桌面门户虚拟屏幕".to_owned(),
            UiLocale::En => "Desktop Portal Virtual Screen".to_owned(),
        };
    }
    if compositor_ipc {
        return match locale {
            UiLocale::ZhCn => "桌面合成器原生虚拟输出".to_owned(),
            UiLocale::En => "Compositor Native Virtual Output".to_owned(),
        };
    }
    tr(locale, TextKey::CapNotProvided).to_owned()
}
