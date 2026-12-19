use pico_ipc::control::{
    OpenXrRuntimeActivationView, OpenXrRuntimeChoice, UiLocale, VrResolutionPreset,
};

use super::labels_and_errors::{
    localize_openxr_error_detail, runtime_choice_label, vr_resolution_label,
};
use super::text_keys::{TextKey, tr};

// =============================================================================
// Parameterized UI Formatting Helpers
// =============================================================================

pub fn format_dp_connect_m3_note(locale: UiLocale, drm_lease_count: u32) -> String {
    match locale {
        UiLocale::ZhCn => format!("M3 阶段启用（本机 DRM Lease 接口: {drm_lease_count}）"),
        UiLocale::En => format!("Enabled in M3 (host DRM Lease connectors: {drm_lease_count})"),
    }
}

pub fn format_lab_dp_pcvr_sub(locale: UiLocale, drm_count: u32) -> String {
    match locale {
        UiLocale::ZhCn => {
            format!("有线 DP 直连将在 M3 阶段启用（本机 DRM Lease 可租用接口: {drm_count}）")
        }
        UiLocale::En => {
            format!(
                "Wired DP direct mode will be enabled in M3 (DRM Lease connectors: {drm_count})"
            )
        }
    }
}

pub fn format_bitrate_subtitle(
    locale: UiLocale,
    min_mbps: u16,
    max_mbps: u16,
    rec_mbps: u16,
    show_600_tick: bool,
) -> String {
    match (locale, show_600_tick) {
        (UiLocale::ZhCn, true) => {
            format!("范围 {min_mbps}..{max_mbps} Mbps · 推荐 {rec_mbps} Mbps · 无线 600 Mbps 刻度")
        }
        (UiLocale::ZhCn, false) => {
            format!("范围 {min_mbps}..{max_mbps} Mbps · 推荐 {rec_mbps} Mbps")
        }
        (UiLocale::En, true) => {
            format!(
                "Range {min_mbps}..{max_mbps} Mbps · Recommended {rec_mbps} Mbps · 600 Mbps wireless mark"
            )
        }
        (UiLocale::En, false) => {
            format!("Range {min_mbps}..{max_mbps} Mbps · Recommended {rec_mbps} Mbps")
        }
    }
}

pub fn format_bitrate_recommended_chip(locale: UiLocale, rec_mbps: u16) -> String {
    match locale {
        UiLocale::ZhCn => format!("推荐 {rec_mbps}M"),
        UiLocale::En => format!("Rec {rec_mbps}M"),
    }
}

pub fn format_disabled_reason(locale: UiLocale, reason: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("已禁用：{reason}"),
        UiLocale::En => format!("Disabled: {reason}"),
    }
}

pub fn format_remaining_secs(locale: UiLocale, secs: u64) -> String {
    match locale {
        UiLocale::ZhCn => format!("剩余 {secs}s"),
        UiLocale::En => format!("{secs}s left"),
    }
}

pub fn format_wireless_connect_body(locale: UiLocale, hmd_name: &str) -> String {
    match locale {
        UiLocale::ZhCn => {
            format!("{hmd_name} 正在尝试连接至本电脑，连接成功后将开启屏幕共享。")
        }
        UiLocale::En => {
            format!(
                "{hmd_name} is requesting to connect to this PC. Accepting will enable screen sharing."
            )
        }
    }
}

pub fn format_submit_failed(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("提交失败：{err}"),
        UiLocale::En => format!("Submission failed: {err}"),
    }
}

pub fn format_high_quality_body(locale: UiLocale, preset: VrResolutionPreset) -> String {
    let label = vr_resolution_label(locale, preset);
    let side = preset.eye_pixels();
    let gpu = preset.gpu_recommendation();
    match locale {
        UiLocale::ZhCn => format!(
            "您已选择「{label}」（{side}×{side}，推荐 {gpu}）。高分辨率会显著增加 GPU 渲染与编码负载，可能导致帧率下降或延迟升高，确定要切换吗？"
        ),
        UiLocale::En => format!(
            "You selected \"{label}\" ({side}x{side}, recommended GPU: {gpu}). High resolution significantly increases GPU rendering and encoding load and may reduce frame rate or increase latency. Switch anyway?"
        ),
    }
}

pub fn format_high_bitrate_body(locale: UiLocale, mbps: u16, rec: u16) -> String {
    match locale {
        UiLocale::ZhCn => format!(
            "当前码率（{mbps} Mbps）高于当前清晰度推荐码率（{rec} Mbps），过高码率可能导致无线网络抖动、画面卡顿或延时增大。如需稳定高码率，建议优化 5G/6G 无线环境。"
        ),
        UiLocale::En => format!(
            "Current bitrate ({mbps} Mbps) exceeds the recommended bitrate ({rec} Mbps) for this resolution preset. Excess bitrate may cause wireless jitter, stutter, or higher latency. Optimize your 5 GHz / 6 GHz Wi-Fi environment for stable streaming."
        ),
    }
}

pub fn format_ultra_bitrate_body(locale: UiLocale, mbps: u16) -> String {
    match locale {
        UiLocale::ZhCn => format!(
            "当前码率已设为 {mbps} Mbps（超过 600 Mbps）。超高码率仅适合极限带宽场景，无线连接下可能会触发自动降码率至 600 Mbps 以内，且容易引发严重延迟与掉帧。"
        ),
        UiLocale::En => format!(
            "Bitrate is set to {mbps} Mbps (above 600 Mbps). Ultra-high bitrates are only suitable for extreme-bandwidth links; wireless connections may auto-cap below 600 Mbps and experience severe latency or frame drops."
        ),
    }
}

pub fn format_got_it_countdown(locale: UiLocale, secs: u8) -> String {
    if secs > 0 {
        match locale {
            UiLocale::ZhCn => format!("我知道了（{secs}s）"),
            UiLocale::En => format!("Got It ({secs}s)"),
        }
    } else {
        tr(locale, TextKey::BtnGotIt).to_owned()
    }
}

pub fn format_openxr_failed_body(locale: UiLocale, detail: &str) -> String {
    let localized = localize_openxr_error_detail(locale, detail);
    match locale {
        UiLocale::ZhCn => {
            format!("系统 OpenXR 运行时切换未能完成，已自动保持原选项。原因：{localized}")
        }
        UiLocale::En => format!(
            "Failed to switch system OpenXR active_runtime.json; previous runtime has been restored. Reason: {localized}"
        ),
    }
}

pub fn format_current_direct_endpoint(locale: UiLocale, ep: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("当前直连端点：{ep}"),
        UiLocale::En => format!("Current direct endpoint: {ep}"),
    }
}

pub fn format_nic_kind(locale: UiLocale, is_wireless: bool) -> &'static str {
    match (locale, is_wireless) {
        (UiLocale::ZhCn, true) => "无线网卡",
        (UiLocale::ZhCn, false) => "有线网卡",
        (UiLocale::En, true) => "Wi-Fi Adapter",
        (UiLocale::En, false) => "Ethernet Adapter",
    }
}

pub fn format_discovered_devices_count(locale: UiLocale, count: usize) -> String {
    match locale {
        UiLocale::ZhCn => format!("局域网已发现设备（{count} 台）"),
        UiLocale::En => format!("Discovered LAN Devices ({count})"),
    }
}

pub fn format_docs_dir_label(locale: UiLocale, path_text: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("文档目录：{path_text}"),
        UiLocale::En => format!("Docs folder: {path_text}"),
    }
}

pub fn format_log_export_desc(locale: UiLocale, buffered_count: usize) -> String {
    match locale {
        UiLocale::ZhCn => format!(
            "将应用内存日志（已缓冲 {buffered_count} 条）与完整服务状态快照一键保存到电脑桌面。"
        ),
        UiLocale::En => format!(
            "Save buffered logs ({buffered_count} entries) and daemon state snapshot to Desktop."
        ),
    }
}

pub fn format_app_version_badge(locale: UiLocale, version: &str) -> String {
    format!("{} V{version}", tr(locale, TextKey::AppTitle))
}

pub fn format_snapshot_rev(locale: UiLocale, rev: u64) -> String {
    match locale {
        UiLocale::ZhCn => format!("快照 #{rev}"),
        UiLocale::En => format!("Snapshot #{rev}"),
    }
}

pub fn format_openxr_dropdown_trigger_label(
    locale: UiLocale,
    online: bool,
    oxr: &OpenXrRuntimeActivationView,
) -> &'static str {
    if !online {
        let fallback = oxr
            .preferred_runtime
            .unwrap_or(OpenXrRuntimeChoice::SteamXr);
        return runtime_choice_label(locale, fallback);
    }
    if oxr.is_unconfigured_display(true) {
        tr(locale, TextKey::OpenXrRuntimeUnset)
    } else {
        let effective = oxr
            .effective_active_or_preferred()
            .unwrap_or(OpenXrRuntimeChoice::SteamXr);
        runtime_choice_label(locale, effective)
    }
}

pub fn format_openxr_summary(
    locale: UiLocale,
    online: bool,
    oxr: &OpenXrRuntimeActivationView,
) -> String {
    let runtime = format_openxr_dropdown_trigger_label(locale, online, oxr);
    let rollback = tr(
        locale,
        if oxr.can_rollback {
            TextKey::Yes
        } else {
            TextKey::No
        },
    );
    match locale {
        UiLocale::ZhCn => format!("当前默认选项：{runtime} · 支持一键回滚：{rollback}"),
        UiLocale::En => format!("Current default: {runtime} · Rollback available: {rollback}"),
    }
}

pub fn format_openxr_mismatch_notice(
    locale: UiLocale,
    oxr: &OpenXrRuntimeActivationView,
) -> String {
    let configured_choice = oxr
        .preferred_runtime
        .or_else(|| oxr.effective_active_or_preferred())
        .unwrap_or(OpenXrRuntimeChoice::SteamXr);
    if configured_choice == OpenXrRuntimeChoice::OpenXr
        && oxr.is_pico_active
        && oxr.xrizer_detected_path.is_some()
        && !oxr.is_xrizer_active
    {
        return match locale {
            UiLocale::ZhCn => {
                "当前 active_runtime.json 已指向 PICO XR，但 openvrpaths.vrpath 尚未指向已检测到的 xrizer。"
                    .to_owned()
            }
            UiLocale::En => {
                "active_runtime.json points to PICO XR, but openvrpaths.vrpath does not point to detected xrizer yet."
                    .to_owned()
            }
        };
    }
    if configured_choice == OpenXrRuntimeChoice::SteamXr
        && !oxr.is_pico_active
        && oxr.is_steamvr_active
        && (oxr.is_xrizer_active || oxr.has_pending_openvr_restore)
    {
        return match locale {
            UiLocale::ZhCn => {
                "当前 active_runtime.json 已指向外部 SteamVR，但 openvrpaths.vrpath 仍有尚未还原的 xrizer 接管配置或备份。"
                    .to_owned()
            }
            UiLocale::En => {
                "active_runtime.json points to external SteamVR, but openvrpaths.vrpath still has an unrestored xrizer takeover or backup."
                    .to_owned()
            }
        };
    }
    if configured_choice == OpenXrRuntimeChoice::SteamXr && oxr.is_pico_active && !oxr.can_rollback
    {
        return match locale {
            UiLocale::ZhCn => {
                "配置项「外部 SteamVR（停用 PICO XR）」本机未安装，磁盘当前已指向 PICO XR。"
                    .to_owned()
            }
            UiLocale::En => {
                "Configured External SteamVR (Disable PICO XR) is not detected; disk currently points to PICO XR."
                    .to_owned()
            }
        };
    }
    let configured = runtime_choice_label(locale, configured_choice);
    match locale {
        UiLocale::ZhCn => format!("磁盘清单指向与当前配置（{configured}）不一致。"),
        UiLocale::En => {
            format!("Disk active_runtime.json does not match configured runtime ({configured}).")
        }
    }
}

pub fn format_xrizer_compat_status(
    locale: UiLocale,
    online: bool,
    oxr: &OpenXrRuntimeActivationView,
) -> String {
    if !online {
        return match locale {
            UiLocale::ZhCn => "OpenVR 兼容层（xrizer）：后台离线，待连接后同步".to_owned(),
            UiLocale::En => "OpenVR compat layer (xrizer): Daemon offline, pending sync".to_owned(),
        };
    }
    match oxr.xrizer_detected_path.as_deref() {
        None if oxr.has_pending_openvr_restore => match locale {
            UiLocale::ZhCn => {
                "OpenVR 兼容层（xrizer）：未检测到，但存在尚未还原的 openvrpaths.vrpath 接管配置或备份"
                    .to_owned()
            }
            UiLocale::En => {
                "OpenVR compat layer (xrizer): Not detected, but an unrestored openvrpaths.vrpath takeover/backup remains"
                    .to_owned()
            }
        },
        None => match locale {
            UiLocale::ZhCn => {
                "OpenVR 兼容层（xrizer）：未检测到（仅启用 OpenXR，不影响原生 OpenXR 应用）"
                    .to_owned()
            }
            UiLocale::En => {
                "OpenVR compat layer (xrizer): Not detected (OpenXR-only; native OpenXR apps unaffected)"
                    .to_owned()
            }
        },
        Some(xdir) if oxr.is_xrizer_active => match locale {
            UiLocale::ZhCn => format!("OpenVR 兼容层（xrizer）：已自动接管（{xdir}）"),
            UiLocale::En => format!("OpenVR compat layer (xrizer): Active ({xdir})"),
        },
        Some(xdir) => match oxr.openvr_active_runtime_path.as_deref() {
            Some(current) => match locale {
                UiLocale::ZhCn => {
                    format!(
                        "OpenVR 兼容层（xrizer）：已检测到（{xdir}），当前 openvrpaths.vrpath 指向 {current}"
                    )
                }
                UiLocale::En => {
                    format!(
                        "OpenVR compat layer (xrizer): Detected ({xdir}); openvrpaths.vrpath points to {current}"
                    )
                }
            },
            None => match locale {
                UiLocale::ZhCn => {
                    format!(
                        "OpenVR 兼容层（xrizer）：已检测到（{xdir}），当前未接管 openvrpaths.vrpath"
                    )
                }
                UiLocale::En => {
                    format!(
                        "OpenVR compat layer (xrizer): Detected ({xdir}); openvrpaths.vrpath not taken over"
                    )
                }
            },
        },
    }
}

pub fn format_manifest_path(locale: UiLocale, path: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("当前清单路径：{path}"),
        UiLocale::En => format!("Active manifest path: {path}"),
    }
}

pub fn format_last_switch_error(locale: UiLocale, err: &str) -> String {
    let localized = localize_openxr_error_detail(locale, err);
    match locale {
        UiLocale::ZhCn => format!("最近一次切换报错：{localized}"),
        UiLocale::En => format!("Last switch error: {localized}"),
    }
}
