use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle};
use gpui_kit::component::{Icon, IconName, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::{ActiveStreamingMode, UiLocale};

use crate::i18n::{self, TextKey, tr};
use crate::state::{
    AgentServiceStatus, TrackingMonitorSnapshot, format_bitrate_kbps, format_clock_drift_ms,
    format_clock_residual_offset_ns, format_monotonic_baseline_delta_ns,
};
use crate::ui::ControlPanelView;
use crate::ui::theme::{
    NativePalette, StatusTone, metric_tile, section_card, section_header, status_pill,
    tabular_nums_features,
};

pub fn tracking_header_badge_state_for_locale(
    online: bool,
    published_pose_count: u64,
    locale: UiLocale,
) -> (StatusTone, String) {
    if !online {
        return (
            StatusTone::Warning,
            tr(locale, TextKey::AgentOffline).to_owned(),
        );
    }
    if published_pose_count > 0 {
        (
            StatusTone::Success,
            i18n::format_tracking_live_badge(locale, published_pose_count),
        )
    } else {
        (
            StatusTone::Neutral,
            tr(locale, TextKey::TrackingBadgeWaiting).to_owned(),
        )
    }
}

pub fn tracking_header_badge_for_service_locale(
    service: AgentServiceStatus,
    published_pose_count: u64,
    locale: UiLocale,
) -> (StatusTone, String) {
    match service {
        AgentServiceStatus::Starting => (
            StatusTone::Info,
            tr(locale, TextKey::AgentStarting).to_owned(),
        ),
        AgentServiceStatus::Stopping => (
            StatusTone::Info,
            tr(locale, TextKey::AgentStopping).to_owned(),
        ),
        AgentServiceStatus::Stopped => (
            StatusTone::Neutral,
            tr(locale, TextKey::AgentStopped).to_owned(),
        ),
        AgentServiceStatus::Offline => (
            StatusTone::Warning,
            tr(locale, TextKey::AgentOffline).to_owned(),
        ),
        AgentServiceStatus::Online => {
            tracking_header_badge_state_for_locale(true, published_pose_count, locale)
        }
    }
}

pub const fn openxr_runtime_badge_state_for_locale(
    online: bool,
    is_pico_active: bool,
    has_error: bool,
    locale: UiLocale,
) -> (StatusTone, &'static str) {
    if !online {
        return (StatusTone::Warning, tr(locale, TextKey::OpenXrBadgeOffline));
    }
    if is_pico_active {
        (StatusTone::Success, tr(locale, TextKey::OpenXrBadgeActive))
    } else if has_error {
        (StatusTone::Danger, tr(locale, TextKey::OpenXrBadgeInactive))
    } else {
        (
            StatusTone::Neutral,
            tr(locale, TextKey::OpenXrBadgeInactive),
        )
    }
}

pub const fn openxr_runtime_badge_for_service_locale(
    service: AgentServiceStatus,
    is_pico_active: bool,
    has_error: bool,
    locale: UiLocale,
) -> (StatusTone, &'static str) {
    match service {
        AgentServiceStatus::Starting => (StatusTone::Info, tr(locale, TextKey::AgentStarting)),
        AgentServiceStatus::Stopping => (StatusTone::Info, tr(locale, TextKey::AgentStopping)),
        AgentServiceStatus::Stopped => {
            (StatusTone::Neutral, tr(locale, TextKey::OpenXrBadgeStopped))
        }
        AgentServiceStatus::Offline => {
            openxr_runtime_badge_state_for_locale(false, is_pico_active, has_error, locale)
        }
        AgentServiceStatus::Online => {
            openxr_runtime_badge_state_for_locale(true, is_pico_active, has_error, locale)
        }
    }
}

pub const fn hmd_link_badge_state_for_locale(
    online: bool,
    hmd_online: bool,
    locale: UiLocale,
) -> (StatusTone, &'static str) {
    if !online {
        return (StatusTone::Warning, tr(locale, TextKey::AgentOffline));
    }
    if hmd_online {
        (StatusTone::Success, tr(locale, TextKey::DeviceOnline))
    } else {
        (StatusTone::Neutral, tr(locale, TextKey::DeviceOffline))
    }
}

pub const fn hmd_link_badge_for_service_locale(
    service: AgentServiceStatus,
    hmd_online: bool,
    locale: UiLocale,
) -> (StatusTone, &'static str) {
    match service {
        AgentServiceStatus::Starting => (StatusTone::Info, tr(locale, TextKey::AgentStarting)),
        AgentServiceStatus::Stopping => (StatusTone::Info, tr(locale, TextKey::AgentStopping)),
        AgentServiceStatus::Stopped => (StatusTone::Neutral, tr(locale, TextKey::AgentStopped)),
        AgentServiceStatus::Offline => hmd_link_badge_state_for_locale(false, hmd_online, locale),
        AgentServiceStatus::Online => hmd_link_badge_state_for_locale(true, hmd_online, locale),
    }
}

/// 渲染「系统与诊断 -> 追踪与链路」子视图：
/// 完整展示 M2-B `StreamingTelemetryView` 与 `TrackingTelemetryView`（含 52 维面捕、26 关节手势、眼追、左右手柄电量与 UDP 探针）。
pub fn render_tracking_link_subview(
    view: &ControlPanelView,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let p = NativePalette::current();
    let locale = view.current_locale();
    let service = view.service_status();
    let service_online = service.is_online();
    let daemon = &view.snapshot.state;
    let monitor = TrackingMonitorSnapshot::build(
        daemon,
        view.latest_tracking_telemetry.as_ref(),
        view.latest_link_telemetry,
        service_online,
    );
    let stream = TrackingMonitorSnapshot::effective_streaming(
        daemon,
        view.latest_streaming_telemetry.as_ref(),
        service_online,
    );
    let t = &monitor.telemetry;

    let (stream_tone, stream_label) = if !service_online {
        (StatusTone::Warning, tr(locale, TextKey::AgentOffline))
    } else {
        match stream.mode {
            ActiveStreamingMode::Idle => (
                StatusTone::Neutral,
                tr(locale, TextKey::StreamModeBadgeIdle),
            ),
            ActiveStreamingMode::Desktop => (
                StatusTone::Success,
                tr(locale, TextKey::StreamModeBadgeDesktop),
            ),
            ActiveStreamingMode::VrStereo => {
                (StatusTone::Success, tr(locale, TextKey::StreamModeBadgeVr))
            }
        }
    };

    let backend_codec = if service_online && !stream.encoder_backend.is_empty() {
        format!("{} · {}", stream.encoder_backend, stream.codec_name)
    } else {
        "—".to_owned()
    };
    let res_text = if service_online && stream.visible_width > 0 && stream.visible_height > 0 {
        i18n::format_resolution_coded(
            locale,
            stream.visible_width,
            stream.visible_height,
            stream.coded_width,
            stream.coded_height,
        )
    } else {
        "—".to_owned()
    };
    let push_rate_text = if service_online && stream.mode != ActiveStreamingMode::Idle {
        i18n::format_stream_fps_summary(
            locale,
            stream.push_fps,
            stream.target_fps,
            stream.hmd_reported_fps,
            &format_bitrate_kbps(stream.push_bitrate_kbps),
        )
    } else {
        "—".to_owned()
    };
    let target_rate_text = if service_online && stream.target_bitrate_kbps > 0 {
        i18n::format_target_pushed_frames(
            locale,
            &format_bitrate_kbps(stream.target_bitrate_kbps),
            stream.pushed_frame_count,
        )
    } else {
        tr(locale, TextKey::NoActiveEncodedStream).to_owned()
    };
    let udp_text = if service_online && stream.udp_probe_active {
        i18n::format_udp_probe_stats(
            locale,
            stream.udp_probe_rtt_us as f64 / 1_000.0,
            stream.udp_probe_loss_ratio * 100.0,
        )
    } else {
        "—".to_owned()
    };
    let target_ceiling_text = if service_online && stream.target_bitrate_kbps > 0 {
        let cur = format_bitrate_kbps(stream.target_bitrate_kbps);
        if stream.abr_ceiling_bitrate_kbps > 0
            && stream.abr_ceiling_bitrate_kbps != stream.target_bitrate_kbps
        {
            format!(
                "{cur} / {}",
                format_bitrate_kbps(stream.abr_ceiling_bitrate_kbps)
            )
        } else {
            cur
        }
    } else {
        "—".to_owned()
    };
    let abr_status_text = if service_online && stream.mode != ActiveStreamingMode::Idle {
        i18n::format_abr_status_summary(
            locale,
            daemon.streaming_settings.game_auto_bitrate,
            stream.abr_active,
            stream.abr_qos_ratio,
        )
    } else {
        "—".to_owned()
    };
    let show_abr_pill =
        service_online && stream.mode != ActiveStreamingMode::Idle && stream.abr_active;

    let fps_str = if t.tracking_hz > 0.0 {
        format!("{:.1} Hz", t.tracking_hz)
    } else {
        "—".to_owned()
    };
    let rtt_str = monitor
        .rtt_ms
        .map(|ms| format!("{ms:.2} ms"))
        .unwrap_or_else(|| "—".to_owned());
    let drift_str = monitor
        .clock_drift_ms
        .map(format_clock_drift_ms)
        .unwrap_or_else(|| "—".to_owned());
    let clock_offset_str = if service_online && t.clock_synced {
        format_clock_residual_offset_ns(t.residual_offset_ns)
    } else {
        "—".to_owned()
    };
    let baseline_aligned_notice = if service_online && t.clock_synced {
        let baseline_ns = if t.aligned_offset_ns != 0 {
            t.aligned_offset_ns
        } else {
            t.ntp_offset_ns
        };
        let delta_text = format_monotonic_baseline_delta_ns(baseline_ns);
        Some(i18n::format_monotonic_baseline_aligned_notice(
            locale,
            &delta_text,
        ))
    } else {
        None
    };

    let fmt_bat = |b: Option<u8>| {
        b.map(|v| format!("{v}%"))
            .unwrap_or_else(|| "--%".to_owned())
    };

    let (track_tone, track_badge) =
        tracking_header_badge_for_service_locale(service, t.published_pose_count, locale);

    v_flex()
        .w_full()
        .gap_3()
        // 卡片 1：M2-B 推流与 UDP 链路探针遥测
        .child(
            section_card(cx)
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(section_header(
                            tr(locale, TextKey::StreamCardTitle),
                            i18n::format_stream_card_subtitle(
                                locale,
                                service_online,
                                stream.mode,
                                Some(&target_rate_text),
                            ),
                            cx,
                        ))
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .when(show_abr_pill, |row| {
                                    row.child(status_pill(
                                        tr(locale, TextKey::AbrBadgeActive),
                                        StatusTone::Warning,
                                        cx,
                                    ))
                                })
                                .child(status_pill(stream_label, stream_tone, cx)),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .grid()
                        .grid_cols(2)
                        .gap_2p5()
                        .child(metric_tile(
                            tr(locale, TextKey::MetricBackendCodec),
                            backend_codec,
                            None,
                            cx,
                        ))
                        .child(metric_tile(
                            tr(locale, TextKey::MetricResolution),
                            res_text,
                            None,
                            cx,
                        ))
                        .child(metric_tile(
                            tr(locale, TextKey::MetricFpsBitrate),
                            push_rate_text,
                            None,
                            cx,
                        ))
                        .child(metric_tile(
                            tr(locale, TextKey::MetricUdpProbe),
                            udp_text,
                            None,
                            cx,
                        ))
                        .child(metric_tile(
                            tr(locale, TextKey::MetricTargetBitrate),
                            target_ceiling_text,
                            None,
                            cx,
                        ))
                        .child(metric_tile(
                            tr(locale, TextKey::MetricAutoBitrateStatus),
                            abr_status_text,
                            None,
                            cx,
                        )),
                ),
        )
        // 卡片 2：90 Hz 追踪与时钟同步遥测
        .child(
            section_card(cx)
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(section_header(
                            tr(locale, TextKey::TrackingCardTitle),
                            i18n::format_tracking_card_subtitle(
                                locale,
                                daemon.openxr_active_sessions,
                                t.session_generation,
                            ),
                            cx,
                        ))
                        .child(status_pill(track_badge, track_tone, cx)),
                )
                .child(
                    div()
                        .w_full()
                        .grid()
                        .grid_cols(4)
                        .gap_2()
                        .child(metric_tile(
                            tr(locale, TextKey::MetricTrackingHz),
                            fps_str,
                            None,
                            cx,
                        ))
                        .child(metric_tile(
                            tr(locale, TextKey::MetricLinkRtt),
                            rtt_str,
                            None,
                            cx,
                        ))
                        .child(metric_tile(
                            tr(locale, TextKey::MetricClockOffset),
                            clock_offset_str,
                            None,
                            cx,
                        ))
                        .child(metric_tile(
                            tr(locale, TextKey::MetricClockDrift),
                            drift_str,
                            None,
                            cx,
                        )),
                )
                .when_some(baseline_aligned_notice, |card, notice| {
                    card.child(
                        div()
                            .w_full()
                            .px_3()
                            .py_1p5()
                            .rounded(px(6.))
                            .bg(p.main_bg)
                            .border_1()
                            .border_color(p.card_border)
                            .text_xs()
                            .font_features(tabular_nums_features())
                            .text_color(p.text_secondary)
                            .child(notice),
                    )
                })
                .child(if !t.hmd_online && t.published_pose_count == 0 {
                    Empty::new()
                        .header(
                            EmptyHeader::new()
                                .media(
                                    EmptyMedia::new()
                                        .child(Icon::new(IconName::Cpu).with_size(Size::Medium)),
                                )
                                .title(EmptyTitle::new().child(tr(locale, TextKey::EmptyPoseTitle)))
                                .description(
                                    EmptyDescription::new().text_color(p.text_secondary).child(
                                        if service_online {
                                            tr(locale, TextKey::EmptyPoseDescOnline)
                                        } else {
                                            tr(locale, TextKey::EmptyPoseDescOffline)
                                        },
                                    ),
                                ),
                        )
                        .into_any_element()
                } else {
                    let (hmd_tone, hmd_label) =
                        hmd_link_badge_for_service_locale(service, t.hmd_online, locale);
                    v_flex()
                        .w_full()
                        .gap_2p5()
                        .child(
                            v_flex()
                                .w_full()
                                .gap_1p5()
                                .p_3()
                                .rounded(px(8.))
                                .bg(p.main_bg)
                                .border_1()
                                .border_color(p.card_border)
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.text_primary)
                                                .child(i18n::format_hmd_pose_title(
                                                    locale,
                                                    &fmt_bat(monitor.hmd_battery_percent),
                                                )),
                                        )
                                        .child(status_pill(hmd_label, hmd_tone, cx)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_features(tabular_nums_features())
                                        .text_color(p.text_secondary)
                                        .child(i18n::format_pose_position(
                                            locale,
                                            t.hmd_position[0],
                                            t.hmd_position[1],
                                            t.hmd_position[2],
                                        )),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_features(tabular_nums_features())
                                        .text_color(p.text_secondary)
                                        .child(i18n::format_pose_orientation(
                                            locale,
                                            t.hmd_orientation[0],
                                            t.hmd_orientation[1],
                                            t.hmd_orientation[2],
                                            t.hmd_orientation[3],
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .grid()
                                .grid_cols(2)
                                .gap_2()
                                .child(metric_tile(
                                    tr(locale, TextKey::LeftControllerStatusBattery),
                                    format!(
                                        "{} · {}",
                                        if t.left_controller_online {
                                            tr(locale, TextKey::DeviceOnline)
                                        } else {
                                            tr(locale, TextKey::DeviceOffline)
                                        },
                                        fmt_bat(monitor.left_controller_battery_percent)
                                    ),
                                    None,
                                    cx,
                                ))
                                .child(metric_tile(
                                    tr(locale, TextKey::RightControllerStatusBattery),
                                    format!(
                                        "{} · {}",
                                        if t.right_controller_online {
                                            tr(locale, TextKey::DeviceOnline)
                                        } else {
                                            tr(locale, TextKey::DeviceOffline)
                                        },
                                        fmt_bat(monitor.right_controller_battery_percent)
                                    ),
                                    None,
                                    cx,
                                )),
                        )
                        .into_any_element()
                })
                // 26 关节手势 / 眼追 / 52 维面捕激活态
                .child(
                    div()
                        .w_full()
                        .grid()
                        .grid_cols(3)
                        .gap_2()
                        .child(feature_status_chip(
                            tr(locale, TextKey::FeatureHandTracking),
                            t.hand_tracking_active,
                            locale,
                            cx,
                        ))
                        .child(feature_status_chip(
                            tr(locale, TextKey::FeatureEyeTracking),
                            t.eye_tracking_active,
                            locale,
                            cx,
                        ))
                        .child(feature_status_chip(
                            tr(locale, TextKey::FeatureFaceTracking),
                            t.face_tracking_active,
                            locale,
                            cx,
                        )),
                ),
        )
}

fn feature_status_chip(
    label: &'static str,
    active: bool,
    locale: UiLocale,
    cx: &App,
) -> impl IntoElement {
    let p = NativePalette::current();
    v_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .justify_between()
        .gap_1p5()
        .px_3()
        .py_2p5()
        .rounded(px(8.))
        .bg(p.main_bg)
        .border_1()
        .border_color(p.card_border)
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_primary)
                .child(label),
        )
        .child(status_pill(
            if active {
                tr(locale, TextKey::FeatureActive)
            } else {
                tr(locale, TextKey::FeatureInactive)
            },
            if active {
                StatusTone::Success
            } else {
                StatusTone::Neutral
            },
            cx,
        ))
}
