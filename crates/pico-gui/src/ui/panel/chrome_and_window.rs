use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::*;
use pico_ipc::control::{ConnectionStateView, UiLocale};
use pico_ipc::time::MonotonicNs;

use crate::export::{export_local_diagnostic_logs, resolve_local_docs_dir};
use crate::i18n::{self, TextKey, tr};
use crate::ipc_client::blocking_shutdown_agent_with_timeout;
use crate::state::{
    CloseWindowDecision, NavPage, ToastNotification, UiModalState, decide_window_close_action,
    enumerate_local_ipv4_interfaces,
};
use crate::ui::icons::{GUEST_AVATAR_SVG, WINDOW_CLOSE_SVG, WINDOW_MINIMIZE_SVG};
use crate::ui::theme::NativePalette;
use crate::ui::{
    ControlPanelView, SIDEBAR_NAV_ITEM_HEIGHT_PX, SIDEBAR_NAV_ITEM_WIDTH_PX, SIDEBAR_WIDTH_PX,
    TOPBAR_HEIGHT_PX,
};

impl ControlPanelView {
    // -------------------------------------------------------------------------
    // 弹窗、日志导出、本地文档与窗口关闭策略
    // -------------------------------------------------------------------------

    pub fn open_modal(&mut self, modal: UiModalState, cx: &mut Context<Self>) {
        self.active_modal = modal;
        cx.notify();
    }

    pub fn dismiss_modal(&mut self, cx: &mut Context<Self>) {
        self.vst_dragging_track = None;
        self.active_modal = UiModalState::None;
        cx.notify();
    }

    /// 处理顶层 `Esc` 按键：按现有状态机关闭可取消弹窗，保留无线接入 30 秒确认与超高码率 3 秒倒计时锁定保护。
    pub fn handle_escape_key(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if matches!(
            self.snapshot.state.connection_state,
            ConnectionStateView::AwaitingWirelessConfirm(_)
        ) {
            return false;
        }
        match &self.active_modal {
            UiModalState::None => false,
            UiModalState::VstColorPicker(_) => {
                self.cancel_vst_color_picker(window, cx);
                window.focus(&self.root_focus_handle, cx);
                true
            }
            UiModalState::StopAgentConfirm(_) => {
                self.cancel_stop_agent_confirm(cx);
                window.focus(&self.root_focus_handle, cx);
                true
            }
            UiModalState::UltraBitrateWarning { .. } => {
                if self.active_modal.can_confirm_ultra_bitrate() {
                    self.dismiss_modal(cx);
                    window.focus(&self.root_focus_handle, cx);
                }
                true
            }
            _ => {
                self.dismiss_modal(cx);
                window.focus(&self.root_focus_handle, cx);
                true
            }
        }
    }

    pub fn open_local_ip_list_modal(&mut self, cx: &mut Context<Self>) {
        self.local_interfaces = enumerate_local_ipv4_interfaces();
        self.active_modal = UiModalState::LocalIpList;
        cx.notify();
    }

    pub fn open_local_docs_dir(&mut self, cx: &mut Context<Self>) {
        let locale = self.current_locale();
        let Some(dir) = resolve_local_docs_dir() else {
            self.toast = Some(ToastNotification::error(
                tr(locale, TextKey::DocsDirNotFoundToast),
                MonotonicNs::now(),
            ));
            cx.notify();
            return;
        };
        let path_str = dir.display().to_string();
        match std::process::Command::new("xdg-open").arg(&dir).spawn() {
            Ok(_) => {
                self.toast = Some(ToastNotification::success(
                    i18n::format_docs_dir_opened_toast(locale, &path_str),
                    MonotonicNs::now(),
                ));
            }
            Err(err) => {
                self.toast = Some(ToastNotification::error(
                    i18n::format_docs_dir_open_err_toast(locale, &path_str, &err.to_string()),
                    MonotonicNs::now(),
                ));
            }
        }
        cx.notify();
    }

    pub fn trigger_export_local_logs(&mut self, cx: &mut Context<Self>) {
        if self.log_export_in_flight {
            return;
        }
        self.log_export_in_flight = true;
        cx.notify();

        let daemon_state = self.snapshot.state.clone();
        let logs_snapshot = self.log_viewer.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn_blocking(move || {
            let res = export_local_diagnostic_logs(&daemon_state, &logs_snapshot, None);
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    view.log_export_in_flight = false;
                    let now = MonotonicNs::now();
                    let locale = view.current_locale();
                    view.toast = Some(match result {
                        Ok(out_path) => ToastNotification::success(
                            i18n::format_log_exported_toast(
                                locale,
                                &out_path.display().to_string(),
                            ),
                            now,
                        ),
                        Err(err) => ToastNotification::error(
                            i18n::format_log_export_err_toast(locale, &err),
                            now,
                        ),
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// 点击右上角关闭按钮或收到窗口关闭请求时，按托盘策略与活跃会话状态执行关闭路由。
    pub fn request_window_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.handle_window_should_close(window, cx) {
            window.remove_window();
        }
    }

    /// 供 `window.on_window_should_close` 调用：返回 `true` 允许立即关闭窗口，`false` 表示已拦截并弹出询问/确认窗。
    pub fn handle_window_should_close(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.allow_close_now.load(Ordering::Acquire) {
            return true;
        }
        let decision = decide_window_close_action(
            self.gui_prefs.prefs().close_to_tray,
            self.service_status().is_online(),
            &self.snapshot.state,
        );
        match decision {
            CloseWindowDecision::AskTrayPreference => {
                self.active_modal = UiModalState::CloseTrayAsk;
                cx.notify();
                false
            }
            CloseWindowDecision::DetachToTray | CloseWindowDecision::QuitImmediately => {
                self.allow_close_now.store(true, Ordering::Release);
                true
            }
            CloseWindowDecision::ConfirmStreamingQuit(risk) => {
                self.active_modal = UiModalState::StreamingQuitConfirm(risk);
                cx.notify();
                false
            }
            CloseWindowDecision::ShutdownAgentAndQuit => {
                self.shutdown_agent_and_allow_close();
                true
            }
        }
    }

    pub fn choose_close_tray_policy(
        &mut self,
        minimize_to_tray: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = self.gui_prefs.set_close_to_tray(minimize_to_tray);
        self.active_modal = UiModalState::None;
        let decision = decide_window_close_action(
            Some(minimize_to_tray),
            self.service_status().is_online(),
            &self.snapshot.state,
        );
        match decision {
            CloseWindowDecision::DetachToTray | CloseWindowDecision::QuitImmediately => {
                self.allow_close_now.store(true, Ordering::Release);
                window.remove_window();
            }
            CloseWindowDecision::ConfirmStreamingQuit(risk) => {
                self.active_modal = UiModalState::StreamingQuitConfirm(risk);
                cx.notify();
            }
            CloseWindowDecision::ShutdownAgentAndQuit => {
                self.shutdown_agent_and_allow_close();
                window.remove_window();
            }
            CloseWindowDecision::AskTrayPreference => {}
        }
    }

    pub fn confirm_shutdown_and_quit(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        self.active_modal = UiModalState::None;
        self.shutdown_agent_and_allow_close();
        window.remove_window();
    }

    fn shutdown_agent_and_allow_close(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
        self.allow_close_now.store(true, Ordering::Release);
        let _ = blocking_shutdown_agent_with_timeout(
            &self.tokio_rt,
            &self.ipc,
            Duration::from_millis(600),
        );
    }

    // -------------------------------------------------------------------------
    // 主界面布局渲染（左 272px 固定栏 + 右弹性主区 + 顶栏 + 底部 Toast + 顶层弹窗）
    // -------------------------------------------------------------------------

    pub(in crate::ui) fn render_sidebar(
        &self,
        p: &NativePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let locale = self.current_locale();
        let current = self.log_subscription.current_page();
        let version = format!("V{}", env!("CARGO_PKG_VERSION"));
        let guest_tooltip = tr(locale, TextKey::GuestModeTooltip);

        v_flex()
            .w(px(SIDEBAR_WIDTH_PX))
            .flex_shrink_0()
            .h_full()
            .justify_between()
            .bg(p.sidebar_bg)
            .border_r_1()
            .border_color(p.divider)
            .child(
                v_flex()
                    // 顶部 96px 品牌区（pad 0 24px，支持鼠标按住拖拽窗口）
                    .child(
                        v_flex()
                            .id("sidebar-drag-brand")
                            .h(px(96.))
                            .px(px(24.))
                            .justify_center()
                            .gap(px(2.))
                            .on_mouse_down(MouseButton::Left, |_, window, _| {
                                window.start_window_move();
                            })
                            .child(
                                div()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.text_primary)
                                    .child(tr(locale, TextKey::AppTitle)),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.text_tertiary)
                                    .child(version),
                            ),
                    )
                    // 导航菜单：原生 3 项 + 1px 分隔线（上下 12px 留白）+ 1 项「系统与诊断」
                    .child(
                        v_flex()
                            .px(px(24.))
                            .gap(px(4.))
                            .children(NavPage::PRIMARY_NATIVE.into_iter().map(|page| {
                                self.render_sidebar_nav_item(page, current == page, locale, p, cx)
                            }))
                            .child(div().w_full().h(px(1.)).my(px(12.)).bg(p.divider))
                            .children(NavPage::LINUX_EXTENSIONS.into_iter().map(|page| {
                                self.render_sidebar_nav_item(page, current == page, locale, p, cx)
                            })),
                    ),
            )
            // 底部免登录访客栏（24×24 几何头像 + 访客模式文案 + 悬停安全说明 Tooltip）
            .child(
                div().px(px(24.)).pb(px(20.)).pt(px(12.)).child(
                    h_flex()
                        .id("sidebar-guest-bar")
                        .w(px(SIDEBAR_NAV_ITEM_WIDTH_PX))
                        .h(px(44.))
                        .px(px(12.))
                        .gap(px(10.))
                        .items_center()
                        .rounded(px(12.))
                        .hover(|style| style.bg(p.nav_hover_bg))
                        .tooltip(move |window, cx| Tooltip::new(guest_tooltip).build(window, cx))
                        .child(
                            Icon::default()
                                .data(GUEST_AVATAR_SVG)
                                .size(px(24.))
                                .text_color(p.text_secondary),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_secondary)
                                .truncate()
                                .child(tr(locale, TextKey::GuestModeLabel)),
                        ),
                ),
            )
    }

    fn render_sidebar_nav_item(
        &self,
        page: NavPage,
        active: bool,
        locale: UiLocale,
        p: &NativePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let icon = match page {
            NavPage::Device => IconName::Network,
            NavPage::Settings => IconName::Settings,
            NavPage::Support => IconName::Info,
            NavPage::SystemDiag => IconName::SquareTerminal,
        };
        let bg = if active {
            p.nav_active_bg
        } else {
            gpui_kit::transparent_black()
        };
        let fg = if active {
            p.text_primary
        } else {
            p.text_secondary
        };

        h_flex()
            .id(("nav-pill", page as usize))
            .w(px(SIDEBAR_NAV_ITEM_WIDTH_PX))
            .h(px(SIDEBAR_NAV_ITEM_HEIGHT_PX))
            .px(px(16.))
            .gap(px(12.))
            .items_center()
            .rounded(px(24.))
            .cursor_pointer()
            .bg(bg)
            .hover({
                let hover_bg = if active {
                    p.nav_active_bg
                } else {
                    p.nav_hover_bg
                };
                move |style| style.bg(hover_bg)
            })
            .on_click(cx.listener(move |view, _, _, cx| {
                view.switch_page(page, cx);
            }))
            .child(Icon::new(icon).size(px(18.)).text_color(fg))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_nowrap()
                    .truncate()
                    .text_size(px(14.))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(fg)
                    .child(page.title_for_locale(locale)),
            )
    }

    pub(in crate::ui) fn render_topbar(
        &self,
        p: &NativePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let locale = self.current_locale();
        h_flex()
            .w_full()
            .h(px(TOPBAR_HEIGHT_PX))
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .pl(px(10.))
            .pr(px(12.))
            // 左侧空白拖拽区
            .child(
                div()
                    .id("topbar-drag-region")
                    .flex_1()
                    .h_full()
                    .on_mouse_down(MouseButton::Left, |_, window, _| {
                        window.start_window_move();
                    }),
            )
            // 右上角仅「最小化」与「关闭」两个窗口按钮（32×24px，无最大化按钮）
            .child(
                h_flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        Button::new("win-btn-minimize")
                            .ghost()
                            .xsmall()
                            .w(px(32.))
                            .h(px(24.))
                            .rounded(px(6.))
                            .tooltip(tr(locale, TextKey::TooltipMinimize))
                            .icon(
                                Icon::default()
                                    .data(WINDOW_MINIMIZE_SVG)
                                    .size(px(14.))
                                    .text_color(p.text_secondary),
                            )
                            .on_click(|_, window, _| {
                                window.minimize_window();
                            }),
                    )
                    .child(
                        Button::new("win-btn-close")
                            .ghost()
                            .xsmall()
                            .w(px(32.))
                            .h(px(24.))
                            .rounded(px(6.))
                            .tooltip(tr(locale, TextKey::TooltipClose))
                            .icon(
                                Icon::default()
                                    .data(WINDOW_CLOSE_SVG)
                                    .size(px(14.))
                                    .text_color(p.text_secondary),
                            )
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.request_window_close(window, cx);
                            })),
                    ),
            )
    }

    pub(in crate::ui) fn render_toast(
        &self,
        p: &NativePalette,
    ) -> Option<impl IntoElement + use<>> {
        let toast = self.toast.as_ref()?;
        let (bg, fg, border) = if toast.is_error {
            (p.toast_err_bg, p.toast_err_fg, p.toast_err_border)
        } else {
            (p.toast_ok_bg, p.toast_ok_fg, p.toast_ok_border)
        };
        let msg = toast.message.clone();
        Some(
            div()
                .absolute()
                .bottom(px(20.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .max_w(px(560.))
                        .px(px(16.))
                        .py(px(9.))
                        .rounded(px(10.))
                        .bg(bg)
                        .border_1()
                        .border_color(border.opacity(0.45))
                        .shadow_md()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .child(msg),
                ),
        )
    }
}
