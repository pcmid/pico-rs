use std::sync::Arc;
use std::time::Duration;

use gpui_kit::*;
use pico_ipc::control::{ControlCommand, OpenXrRuntimeChoice, UiLanguagePreference, UiLocale};
use pico_ipc::time::MonotonicNs;

use crate::agent_launcher::{DEFAULT_AGENT_STARTUP_TIMEOUT, launch_agent_and_wait};
use crate::i18n::{self, TextKey, tr};
use crate::ipc_client::ControlClientError;
use crate::state::{
    StopCommandFailure, StopRequestOutcome, ToastNotification, UiModalState,
    validate_manual_ipv4_target_for_locale,
};
use crate::ui::ControlPanelView;

/// 等待 `ShutdownAgent` 确认回包后连接断开的最长宽限时长（防止异常服务端永久卡在「正在停止…」）。
const STOP_AGENT_DISCONNECT_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

enum StopAgentAsyncOutcome {
    Command(Result<(), StopCommandFailure>),
    WaitTimeout,
}

impl ControlPanelView {
    pub fn current_language_pref(&self) -> UiLanguagePreference {
        self.pending_ui_language
            .unwrap_or(self.snapshot.state.ui_language)
    }

    pub fn current_locale(&self) -> UiLocale {
        self.current_language_pref().resolve_system()
    }

    pub(in crate::ui) fn apply_locale_chrome(
        &mut self,
        locale: UiLocale,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.applied_chrome_locale = locale;
        window.set_window_title(tr(locale, TextKey::AppTitle));
        self.manual_ip_input.update(cx, |input, cx| {
            input.set_placeholder(tr(locale, TextKey::ManualIpPlaceholder), window, cx);
        });
        self.log_search_input.update(cx, |input, cx| {
            input.set_placeholder(tr(locale, TextKey::LogSearchPlaceholder), window, cx);
        });
    }

    pub(super) fn dispatch_set_ui_language(
        &mut self,
        pref: UiLanguagePreference,
        cx: &mut Context<Self>,
    ) {
        self.ui_language_req_seq = self.ui_language_req_seq.wrapping_add(1);
        let req_seq = self.ui_language_req_seq;
        self.ui_language_in_flight = true;

        let ipc = self.ipc.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = ipc.set_ui_language(pref).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    if view.ui_language_req_seq != req_seq {
                        return;
                    }
                    view.ui_language_in_flight = false;
                    match result {
                        Ok(()) => {
                            if view.snapshot.state.ui_language == pref {
                                view.pending_ui_language = None;
                            }
                        }
                        Err(err) => {
                            view.pending_ui_language = None;
                            view.ui_language_pending_offline_sync = false;
                            let locale = view.current_locale();
                            let detail = i18n::control_client_error_message(locale, &err);
                            view.toast = Some(ToastNotification::error(
                                i18n::format_save_language_pref_err(locale, &detail),
                                MonotonicNs::now(),
                            ));
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn set_ui_language_pref(
        &mut self,
        pref: UiLanguagePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_ui_language = Some(pref);
        let locale = self.current_locale();
        self.apply_locale_chrome(locale, window, cx);

        if self.link_status.is_connected() {
            self.ui_language_pending_offline_sync = false;
            if self.snapshot.state.ui_language == pref && !self.ui_language_in_flight {
                self.pending_ui_language = None;
            } else {
                self.dispatch_set_ui_language(pref, cx);
            }
        } else {
            self.ui_language_pending_offline_sync = true;
            self.ui_language_in_flight = false;
        }
        cx.notify();
    }

    pub fn set_close_to_tray_pref(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if let Err(err) = self.gui_prefs.set_close_to_tray(enabled) {
            let locale = self.current_locale();
            self.toast = Some(ToastNotification::error(
                i18n::format_save_tray_pref_err(locale, &err.to_string()),
                MonotonicNs::now(),
            ));
        }
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // OpenXR 运行时切换（日常由「设置 -> 实验室」触发，异常失步时供诊断卡片重写修复复用）
    // -------------------------------------------------------------------------

    pub fn request_switch_openxr_runtime_choice(
        &mut self,
        choice: OpenXrRuntimeChoice,
        cx: &mut Context<Self>,
    ) {
        if self.runtime_switch_in_flight || !self.service_status().allows_mutations() {
            return;
        }
        let oxr = &self.snapshot.state.openxr_runtime;
        if oxr.is_choice_disabled(choice) || oxr.is_choice_unchanged(choice) {
            return;
        }
        let activate_pico = choice == OpenXrRuntimeChoice::OpenXr;
        self.runtime_switch_in_flight = true;
        cx.notify();

        let ipc = self.ipc.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = ipc.set_system_openxr_runtime(activate_pico).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    view.runtime_switch_in_flight = false;
                    if let Err(err) = result {
                        let locale = view.current_locale();
                        let detail = i18n::control_client_error_message(locale, &err);
                        view.active_modal = UiModalState::OpenXrSwitchFailed { detail };
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // -------------------------------------------------------------------------
    // 后台服务启停、手动拨号、断开、无线 30s 确认
    // -------------------------------------------------------------------------

    pub fn maybe_autostart_agent(&mut self, cx: &mut Context<Self>) -> bool {
        if self.agent_control.take_startup_autostart(&self.link_status) {
            self.trigger_start_agent(cx);
            true
        } else {
            false
        }
    }

    pub fn trigger_start_agent(&mut self, cx: &mut Context<Self>) {
        if !self.agent_control.begin_start(&self.link_status) {
            return;
        }
        cx.notify();

        let ipc = self.ipc.clone();
        let runtime_paths = self.runtime_paths.clone();
        let locale = self.current_locale();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = launch_agent_and_wait(&runtime_paths, &ipc, DEFAULT_AGENT_STARTUP_TIMEOUT)
                .await
                .map(|_| ())
                .map_err(|err| err.user_message_for_locale(locale));
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    view.agent_control.finish_start(result, &view.link_status);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn trigger_stop_agent(&mut self, cx: &mut Context<Self>) {
        match self
            .agent_control
            .request_stop(&self.link_status, &self.snapshot.state)
        {
            StopRequestOutcome::Ignored => {}
            StopRequestOutcome::NeedsConfirmation => {
                if let Some(risk) = self.agent_control.pending_stop_confirm() {
                    self.active_modal = UiModalState::StopAgentConfirm(risk.clone());
                }
                cx.notify();
            }
            StopRequestOutcome::ProceedImmediately => {
                cx.notify();
                self.execute_stop_agent(cx);
            }
        }
    }

    pub fn confirm_stop_agent(&mut self, cx: &mut Context<Self>) {
        self.active_modal = UiModalState::None;
        if !self.agent_control.confirm_stop(&self.link_status) {
            cx.notify();
            return;
        }
        cx.notify();
        self.execute_stop_agent(cx);
    }

    pub fn cancel_stop_agent_confirm(&mut self, cx: &mut Context<Self>) {
        self.agent_control.cancel_stop_confirm();
        if matches!(self.active_modal, UiModalState::StopAgentConfirm(_)) {
            self.active_modal = UiModalState::None;
        }
        cx.notify();
    }

    fn execute_stop_agent(&mut self, cx: &mut Context<Self>) {
        let ipc = self.ipc.clone();
        let locale = self.current_locale();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let outcome = match ipc.shutdown_agent().await {
                Ok(()) => {
                    let mut link_rx = ipc.link_receiver();
                    let wait_offline =
                        tokio::time::timeout(STOP_AGENT_DISCONNECT_WAIT_TIMEOUT, async move {
                            while link_rx.borrow().is_connected() {
                                if link_rx.changed().await.is_err() {
                                    break;
                                }
                            }
                        })
                        .await;
                    match wait_offline {
                        Ok(()) => StopAgentAsyncOutcome::Command(Ok(())),
                        Err(_) => StopAgentAsyncOutcome::WaitTimeout,
                    }
                }
                Err(ControlClientError::Disconnected | ControlClientError::Offline) => {
                    StopAgentAsyncOutcome::Command(Err(StopCommandFailure::ExpectedDisconnect))
                }
                Err(err) => {
                    let detail = i18n::control_client_error_message(locale, &err);
                    StopAgentAsyncOutcome::Command(Err(StopCommandFailure::Error(
                        i18n::format_stop_agent_err(locale, &detail),
                    )))
                }
            };
            let _ = tx.send(outcome);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(outcome) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    match outcome {
                        StopAgentAsyncOutcome::Command(res) => {
                            view.agent_control
                                .finish_stop_command(res, &view.link_status);
                        }
                        StopAgentAsyncOutcome::WaitTimeout => {
                            view.agent_control
                                .finish_stop_wait_timeout(&view.link_status);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn fill_manual_ip_target(
        &mut self,
        target: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.manual_connect.input = target.to_owned();
        self.manual_connect.validation_error = None;
        self.manual_ip_input.update(cx, |input, cx| {
            input.set_value(target, window, cx);
        });
        cx.notify();
    }

    pub fn submit_manual_ip_probe(&mut self, cx: &mut Context<Self>) {
        if self.manual_connect.in_flight {
            return;
        }
        let raw = self.manual_ip_input.read(cx).value().to_string();
        self.manual_connect.input = raw.clone();

        let locale = self.current_locale();
        let parsed = match validate_manual_ipv4_target_for_locale(&raw, locale) {
            Ok(target) => target,
            Err(err) => {
                self.manual_connect.validation_error = Some(err);
                self.manual_connect.feedback = None;
                cx.notify();
                return;
            }
        };

        self.manual_connect.validation_error = None;
        self.manual_connect.feedback = None;
        self.manual_connect.in_flight = true;
        cx.notify();

        let ipc = self.ipc.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let peer_ip = parsed.peer_ip.clone();
        let peer_port = parsed.peer_port;
        rt.spawn(async move {
            let res = ipc.connect_manual_peer(peer_ip, peer_port).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    view.manual_connect.in_flight = false;
                    let locale = view.current_locale();
                    match result {
                        Ok(()) => {
                            view.manual_connect.feedback =
                                Some(Ok(i18n::format_manual_probe_sent(locale, &parsed.peer_ip)));
                        }
                        Err(err) => {
                            let detail = i18n::control_client_error_message(locale, &err);
                            view.manual_connect.feedback =
                                Some(Err(i18n::format_manual_probe_err(locale, &detail)));
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn trigger_disconnect(&mut self, cx: &mut Context<Self>) {
        if self.disconnect_in_flight {
            return;
        }
        self.disconnect_in_flight = true;
        self.disconnect_feedback = None;
        cx.notify();

        let ipc = self.ipc.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = ipc
                .send_command(ControlCommand::DisconnectActiveSession)
                .await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    view.disconnect_in_flight = false;
                    let locale = view.current_locale();
                    view.disconnect_feedback = Some(match result {
                        Ok(()) => Ok(tr(locale, TextKey::DisconnectSentNotice).to_owned()),
                        Err(err) => {
                            let detail = i18n::control_client_error_message(locale, &err);
                            let msg = i18n::format_disconnect_err(locale, &detail);
                            view.toast =
                                Some(ToastNotification::error(msg.clone(), MonotonicNs::now()));
                            Err(msg)
                        }
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn submit_wireless_decision(
        &mut self,
        cmd: ControlCommand,
        accept: bool,
        cx: &mut Context<Self>,
    ) {
        if self.wireless_confirm_in_flight {
            return;
        }
        self.wireless_confirm_in_flight = true;
        self.wireless_confirm_error = None;
        cx.notify();

        let ipc = self.ipc.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = ipc.send_command(cmd).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    view.wireless_confirm_in_flight = false;
                    if let Err(err) = result {
                        let locale = view.current_locale();
                        let detail = i18n::control_client_error_message(locale, &err);
                        view.wireless_confirm_error = Some(
                            i18n::format_wireless_confirm_action_err(locale, accept, &detail),
                        );
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
}
