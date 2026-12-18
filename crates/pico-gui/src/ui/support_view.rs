use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::*;

use crate::export::resolve_local_docs_dir;
use crate::i18n::{self, TextKey, tr};
use crate::ui::ControlPanelView;
use crate::ui::theme::{
    NativePalette, native_primary_button, native_secondary_button, tabular_nums_features,
};

/// 渲染原生风格「帮助中心」页（限宽 `622px` 垂直卡片流）：
/// 1. 本地使用帮助与协议文档入口（引导查看本地 `docs/` 文档，不放失效外网/登录死入口）；
/// 2. 「本地日志导出」卡片（点击后变 `正在整理日志…` 并禁用，落盘 `~/Desktop` 或 `$XDG_STATE_HOME/pico-rs/exports/` 并弹 4 秒结果 Toast）。
pub fn render_support_page(
    view: &ControlPanelView,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let p = NativePalette::current();
    let locale = view.current_locale();
    let docs_dir = resolve_local_docs_dir();
    let docs_path_text = docs_dir
        .as_ref()
        .map(|d| d.display().to_string())
        .unwrap_or_else(|| tr(locale, TextKey::SupportLocalDocsFallback).to_owned());
    let exporting = view.log_export_in_flight;
    let buffered_count = view.log_viewer.total_entries();

    v_flex()
        .size_full()
        .min_h_0()
        .items_center()
        .pt(px(16.))
        .child(
            div()
                .id("support-scroll-area")
                .flex_1()
                .w_full()
                .min_h_0()
                .overflow_y_scrollbar()
                .child(
                    v_flex().w_full().items_center().px_6().pb_8().child(
                        v_flex()
                            .w_full()
                            .max_w(px(622.))
                            .gap_2()
                            // 页头
                            .child(
                                v_flex()
                                    .pb_2p5()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(24.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(p.text_primary)
                                            .child(tr(locale, TextKey::SupportTitle)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(p.text_secondary)
                                            .child(tr(locale, TextKey::SupportSubtitle)),
                                    ),
                            )
                            // 卡片 1：本地使用帮助与协议文档（高 72px）
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_h(px(72.))
                                    .px_5()
                                    .py_4()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .rounded(px(12.))
                                    .bg(p.card_bg)
                                    .border_1()
                                    .border_color(p.card_border)
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_size(px(15.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.text_primary)
                                                    .child(tr(
                                                        locale,
                                                        TextKey::SupportLocalDocsTitle,
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .min_w_0()
                                                    .text_size(px(12.5))
                                                    .text_color(p.text_secondary)
                                                    .child(i18n::format_docs_dir_label(
                                                        locale,
                                                        &docs_path_text,
                                                    )),
                                            ),
                                    )
                                    .child(
                                        native_secondary_button("btn-support-open-docs", p)
                                            .flex_shrink_0()
                                            .h(px(36.))
                                            .px_4()
                                            .rounded_full()
                                            .label(tr(locale, TextKey::BtnOpenDocsDir))
                                            .disabled(docs_dir.is_none())
                                            .on_click(cx.listener(|view, _, _, cx| {
                                                view.open_local_docs_dir(cx);
                                            })),
                                    ),
                            )
                            // 卡片 2：本地日志导出（高 96px，点击变「正在整理日志…」并禁用）
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_h(px(96.))
                                    .px_5()
                                    .py_4()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .rounded(px(12.))
                                    .bg(p.card_bg)
                                    .border_1()
                                    .border_color(p.card_border)
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_size(px(15.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.text_primary)
                                                    .child(tr(
                                                        locale,
                                                        TextKey::SupportLogExportTitle,
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .text_color(p.text_secondary)
                                                    .child(i18n::format_log_export_desc(
                                                        locale,
                                                        buffered_count,
                                                    )),
                                            ),
                                    )
                                    .child(
                                        native_primary_button("btn-support-export-logs", p)
                                            .h(px(38.))
                                            .px_5()
                                            .rounded_full()
                                            .label(if exporting {
                                                tr(locale, TextKey::BtnPreparingLogs)
                                            } else {
                                                tr(locale, TextKey::BtnExport)
                                            })
                                            .loading(exporting)
                                            .disabled(exporting)
                                            .on_click(cx.listener(|view, _, _, cx| {
                                                view.trigger_export_local_logs(cx);
                                            })),
                                    ),
                            )
                            // 卡片 3：版本与免登录直连说明
                            .child(
                                v_flex()
                                    .w_full()
                                    .px_5()
                                    .py_4()
                                    .gap_2()
                                    .rounded(px(12.))
                                    .bg(p.card_bg)
                                    .border_1()
                                    .border_color(p.card_border)
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        Icon::new(IconName::Info)
                                                            .with_size(Size::Small)
                                                            .text_color(p.text_secondary),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(15.))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(p.text_primary)
                                                            .child(tr(
                                                                locale,
                                                                TextKey::SupportPrivacyTitle,
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_features(tabular_nums_features())
                                                    .text_color(p.text_tertiary)
                                                    .child(i18n::format_app_version_badge(
                                                        locale,
                                                        env!("CARGO_PKG_VERSION"),
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(p.text_secondary)
                                            .child(tr(locale, TextKey::SupportPrivacyBody)),
                                    ),
                            ),
                    ),
                ),
        )
}
