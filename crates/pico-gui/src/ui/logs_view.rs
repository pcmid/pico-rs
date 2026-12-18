use std::rc::Rc;

use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle};
use gpui_kit::component::input::Input;
use gpui_kit::component::v_virtual_list;
use gpui_kit::component::{Icon, IconName, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pico_ipc::control::{DiagnosticLogLevel, UiLocale};

use crate::i18n::{self, TextKey, tr};
use crate::state::{AgentServiceStatus, log_level_label_for_locale, log_level_short};
use crate::ui::ControlPanelView;
use crate::ui::theme::{
    NativeButton, NativeButtonKind, NativePalette, StatusTone, log_level_text_color,
    native_primary_button, native_secondary_button, section_card, status_banner, status_pill,
    tabular_nums_features,
};

pub fn logs_subscription_badge_state_for_locale(
    online: bool,
    active_sub: DiagnosticLogLevel,
    locale: UiLocale,
) -> (StatusTone, String) {
    if !online {
        return (
            StatusTone::Warning,
            tr(locale, TextKey::LogsBadgeOffline).to_owned(),
        );
    }
    let tone = match active_sub {
        DiagnosticLogLevel::Debug | DiagnosticLogLevel::Trace => StatusTone::Warning,
        DiagnosticLogLevel::Info => StatusTone::Info,
        DiagnosticLogLevel::Warn | DiagnosticLogLevel::Error => StatusTone::Neutral,
    };
    (tone, i18n::format_logs_sub_badge(locale, active_sub))
}

pub fn logs_subscription_badge_for_service_locale(
    service: AgentServiceStatus,
    active_sub: DiagnosticLogLevel,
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
            tr(locale, TextKey::LogsBadgeStopped).to_owned(),
        ),
        AgentServiceStatus::Offline => {
            logs_subscription_badge_state_for_locale(false, active_sub, locale)
        }
        AgentServiceStatus::Online => {
            logs_subscription_badge_state_for_locale(true, active_sub, locale)
        }
    }
}

const LOG_LEVELS: [DiagnosticLogLevel; 5] = [
    DiagnosticLogLevel::Error,
    DiagnosticLogLevel::Warn,
    DiagnosticLogLevel::Info,
    DiagnosticLogLevel::Debug,
    DiagnosticLogLevel::Trace,
];

/// 渲染「系统与诊断 -> 诊断日志」子视图：
/// - 关键字搜索 + `Error / Warn / Info / Debug / Trace` 5 级过滤；
/// - 2,000 条环形缓冲 `v_virtual_list` 虚拟滚动列表；
/// - 丢弃计数横幅、清空与一键导出（离开此子视图自动降回 `Warn` 订阅）。
pub fn render_diagnostic_logs_subview(
    view: &ControlPanelView,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let p = NativePalette::current();
    let locale = view.current_locale();
    let service = view.service_status();
    let active_sub = view.log_subscription.active_subscription_level();
    let selected_level = view.log_viewer.filter_level;
    let dropped_total = view.log_viewer.total_dropped_logs();
    let total_buffered = view.log_viewer.total_entries();
    let matched_count = view.log_viewer.filtered_entries().len();
    let exporting = view.log_export_in_flight;

    let (sub_tone, sub_label) =
        logs_subscription_badge_for_service_locale(service, active_sub, locale);

    // 为 v_virtual_list 预计算固定行高列表（最新日志倒序排在最上方）
    let item_sizes = Rc::new(vec![size(px(620.), px(28.)); matched_count]);

    v_flex()
        .w_full()
        .flex_1()
        .min_h_0()
        .gap_3()
        .when(dropped_total > 0, |this| {
            this.child(status_banner(
                "alert-dropped-logs",
                StatusTone::Warning,
                Some(tr(locale, TextKey::LogsDropBannerTitle).into()),
                i18n::format_logs_drop_banner_body(
                    locale,
                    dropped_total,
                    view.log_viewer.server_dropped_logs,
                    view.log_viewer.client_dropped_logs,
                ),
                cx,
            ))
        })
        .when_some(view.log_subscription_notice.as_ref(), |this, notice| {
            this.child(status_banner(
                "alert-log-sub-notice",
                StatusTone::Info,
                None,
                notice.clone(),
                cx,
            ))
        })
        // 筛选与操作工具栏
        .child(
            section_card(cx)
                .gap_2p5()
                .p_4()
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(status_pill(sub_label, sub_tone, cx))
                        .child(
                            div()
                                .text_xs()
                                .font_features(tabular_nums_features())
                                .text_color(p.text_secondary)
                                .child(i18n::format_logs_count_hint(
                                    locale,
                                    matched_count,
                                    total_buffered,
                                )),
                        ),
                )
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&view.log_search_input).xsmall().cleanable(true)),
                        )
                        .child(
                            native_secondary_button("btn-log-reset", p)
                                .xsmall()
                                .rounded_full()
                                .label(tr(locale, TextKey::BtnReset))
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.reset_log_filters(window, cx);
                                })),
                        )
                        .child(
                            native_secondary_button("btn-log-clear", p)
                                .xsmall()
                                .rounded_full()
                                .icon(Icon::new(IconName::Delete).with_size(Size::XSmall))
                                .label(tr(locale, TextKey::BtnClear))
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.log_viewer.clear();
                                    cx.notify();
                                })),
                        )
                        .child(
                            native_primary_button("btn-log-export", p)
                                .xsmall()
                                .rounded_full()
                                .label(if exporting {
                                    tr(locale, TextKey::BtnExporting)
                                } else {
                                    tr(locale, TextKey::BtnExportLogs)
                                })
                                .loading(exporting)
                                .disabled(exporting)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.trigger_export_local_logs(cx);
                                })),
                        ),
                )
                .child(h_flex().w_full().gap_1p5().flex_wrap().children(
                    LOG_LEVELS.into_iter().enumerate().map(|(ix, level)| {
                        let is_active = selected_level == level;
                        let kind = if is_active {
                            NativeButtonKind::Primary
                        } else {
                            NativeButtonKind::Secondary
                        };
                        NativeButton::new(("btn-log-level", ix), kind, p)
                            .xsmall()
                            .rounded_full()
                            .label(log_level_label_for_locale(locale, level))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.select_log_level(level, cx);
                            }))
                    }),
                )),
        )
        // 日志虚拟滚动列表主体
        .child(
            section_card(cx)
                .flex_1()
                .min_h(px(220.))
                .p_3()
                .child(if matched_count == 0 {
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Empty::new().header(
                                EmptyHeader::new()
                                    .media(EmptyMedia::new().child(
                                        Icon::new(IconName::SquareTerminal).with_size(Size::Medium),
                                    ))
                                    .title(EmptyTitle::new().child(if total_buffered == 0 {
                                        tr(locale, TextKey::EmptyLogsNoDataTitle)
                                    } else {
                                        tr(locale, TextKey::EmptyLogsNoMatchTitle)
                                    }))
                                    .description(
                                        EmptyDescription::new().text_color(p.text_secondary).child(
                                            if total_buffered == 0 {
                                                tr(locale, TextKey::EmptyLogsNoDataDesc)
                                            } else {
                                                tr(locale, TextKey::EmptyLogsNoMatchDesc)
                                            },
                                        ),
                                    ),
                            ),
                        )
                        .into_any_element()
                } else {
                    v_virtual_list(
                        cx.entity().clone(),
                        "diag-logs-virtual-list",
                        item_sizes,
                        move |view, range, _window, cx| {
                            let filtered = view.log_viewer.filtered_entries();
                            let total = filtered.len();
                            let p_inner = NativePalette::current();
                            range
                                .filter_map(|row_ix| {
                                    let rev_idx = total.checked_sub(1 + row_ix)?;
                                    let entry = *filtered.get(rev_idx)?;
                                    let fg = log_level_text_color(entry.level, cx);
                                    let secs = entry.timestamp.as_ms() / 1_000;
                                    let ms = entry.timestamp.as_ms() % 1_000;
                                    Some(
                                        h_flex()
                                            .w_full()
                                            .h(px(28.))
                                            .items_center()
                                            .gap_2p5()
                                            .px_2p5()
                                            .rounded(px(6.))
                                            .bg(if row_ix % 2 == 0 {
                                                p_inner.main_bg
                                            } else {
                                                p_inner.card_bg
                                            })
                                            .child(
                                                div()
                                                    .w(px(96.))
                                                    .flex_shrink_0()
                                                    .text_size(px(11.))
                                                    .font_features(tabular_nums_features())
                                                    .whitespace_nowrap()
                                                    .text_color(p_inner.text_tertiary)
                                                    .child(format!("{secs}.{ms:03}")),
                                            )
                                            .child(
                                                div()
                                                    .w(px(44.))
                                                    .flex_shrink_0()
                                                    .text_size(px(11.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .whitespace_nowrap()
                                                    .text_color(fg)
                                                    .child(log_level_short(entry.level)),
                                            )
                                            .child(
                                                div()
                                                    .w(px(136.))
                                                    .flex_shrink_0()
                                                    .text_size(px(11.))
                                                    .text_color(p_inner.text_secondary)
                                                    .truncate()
                                                    .child(entry.target.clone()),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_size(px(11.))
                                                    .text_color(p_inner.text_primary)
                                                    .truncate()
                                                    .child(entry.message.clone()),
                                            ),
                                    )
                                })
                                .collect()
                        },
                    )
                    .track_scroll(&view.log_virtual_scroll)
                    .size_full()
                    .into_any_element()
                }),
        )
}
