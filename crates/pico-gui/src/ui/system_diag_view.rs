use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use pico_ipc::control::UiLocale;

use crate::i18n::{self, TextKey, tr};
use crate::state::{
    AgentServiceStatus, SystemDiagSubTab, format_encoder_backends_for_locale,
    format_supported_codecs_for_locale,
};
use crate::ui::ControlPanelView;
use crate::ui::logs_view::render_diagnostic_logs_subview;
use crate::ui::theme::{
    NativePalette, StatusTone, native_disconnect_button, native_primary_button,
    native_secondary_button, section_card, section_header, status_banner,
    status_banner_with_action, status_notice, status_pill, tabular_nums_features,
};
use crate::ui::tracking_view::{
    openxr_runtime_badge_for_service_locale, render_tracking_link_subview,
};

/// 渲染方案 B 扩展页「系统与诊断」：
/// 顶部居中胶囊分段栏切换 `服务与硬件 | 追踪与链路 | 诊断日志` 三个子视图。
pub fn render_system_diag_page(
    view: &ControlPanelView,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let p = NativePalette::current();
    let locale = view.current_locale();
    let active_tab = view.log_subscription.diag_sub_tab();
    let is_logs = active_tab == SystemDiagSubTab::DiagnosticLogs;

    v_flex()
        .size_full()
        .min_h_0()
        .items_center()
        .pt(px(8.))
        // 顶部与「设置」页同款的居中胶囊分段栏（固定在顶部不随下方内容滚出可视区）
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .justify_center()
                .pb_4()
                .px_6()
                .child(render_diag_segmented_bar(active_tab, locale, p, cx)),
        )
        .child(if is_logs {
            // 诊断日志占满可用高度，使用 virtual_list 虚拟滚动
            v_flex()
                .flex_1()
                .w_full()
                .min_h_0()
                .items_center()
                .px_6()
                .pb_5()
                .child(
                    v_flex()
                        .size_full()
                        .max_w(px(860.))
                        .min_h_0()
                        .child(render_diagnostic_logs_subview(view, cx)),
                )
                .into_any_element()
        } else {
            div()
                .id("system-diag-scroll-area")
                .flex_1()
                .w_full()
                .min_h_0()
                .overflow_y_scrollbar()
                .child(
                    v_flex().w_full().items_center().px_6().pb_8().child(
                        v_flex()
                            .w_full()
                            .max_w(px(622.))
                            .gap_3()
                            .child(match active_tab {
                                SystemDiagSubTab::ServiceHardware => {
                                    render_service_hardware_subview(view, p, cx).into_any_element()
                                }
                                SystemDiagSubTab::TrackingLink => {
                                    render_tracking_link_subview(view, cx).into_any_element()
                                }
                                SystemDiagSubTab::DiagnosticLogs => div().into_any_element(),
                            }),
                    ),
                )
                .into_any_element()
        })
}

fn render_diag_segmented_bar(
    active: SystemDiagSubTab,
    locale: UiLocale,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    h_flex()
        .h(px(48.))
        .p(px(4.))
        .rounded(px(26.))
        .bg(p.segmented_track_bg)
        .items_center()
        .gap(px(2.))
        .children(
            SystemDiagSubTab::ALL
                .into_iter()
                .enumerate()
                .map(|(ix, tab)| {
                    let is_active = tab == active;
                    div()
                        .id(("diag-subtab", ix))
                        .min_w(px(124.))
                        .px_4()
                        .h(px(40.))
                        .rounded(px(20.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .when(is_active, |d| {
                            d.bg(p.segmented_active_bg)
                                .text_color(p.text_primary)
                                .font_weight(FontWeight::BOLD)
                                .shadow_xs()
                        })
                        .when(!is_active, |d| {
                            d.text_color(p.text_secondary)
                                .font_weight(FontWeight::MEDIUM)
                                .hover(|s| s.bg(p.nav_hover_bg).text_color(p.text_primary))
                        })
                        .text_sm()
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.switch_diag_sub_tab(tab, cx);
                        }))
                        .child(tab.title_for_locale(locale))
                }),
        )
}

fn render_service_hardware_subview(
    view: &ControlPanelView,
    p: NativePalette,
    cx: &mut Context<ControlPanelView>,
) -> impl IntoElement {
    let locale = view.current_locale();
    let service = view.service_status();
    let online = service.allows_mutations();
    let daemon = &view.snapshot.state;
    let oxr = &daemon.openxr_runtime;
    let caps = &daemon.host_capabilities;
    let starting = view.agent_control.is_starting();
    let stopping = view.agent_control.is_stopping();
    let can_start = view.agent_control.can_start(&view.link_status);
    let can_stop = view.agent_control.can_stop(&view.link_status);
    let agent_error = view.agent_control.last_error_for_locale(locale);
    let agent_notice = view.agent_control.last_notice_for_locale(locale);
    let has_err = agent_error.is_some();

    let (svc_tone, svc_label, svc_desc) = match service {
        AgentServiceStatus::Online => (
            StatusTone::Success,
            tr(locale, TextKey::ServiceRunningBadge),
            tr(locale, TextKey::ServiceRunningDesc),
        ),
        AgentServiceStatus::Starting => (
            StatusTone::Info,
            tr(locale, TextKey::ServiceStartingBadge),
            tr(locale, TextKey::ServiceStartingDesc),
        ),
        AgentServiceStatus::Stopping => (
            StatusTone::Info,
            tr(locale, TextKey::ServiceStoppingBadge),
            tr(locale, TextKey::ServiceStoppingDesc),
        ),
        AgentServiceStatus::Stopped => (
            StatusTone::Neutral,
            tr(locale, TextKey::ServiceStoppedBadge),
            tr(locale, TextKey::ServiceStoppedDesc),
        ),
        AgentServiceStatus::Offline => (
            StatusTone::Warning,
            tr(locale, TextKey::ServiceNotRunningBadge),
            tr(locale, TextKey::ServiceNotRunningDesc),
        ),
    };

    let (oxr_tone, oxr_label) = openxr_runtime_badge_for_service_locale(
        service,
        oxr.is_pico_active,
        oxr.last_error.is_some(),
        locale,
    );
    let oxr_mismatch_repair = oxr.mismatch_repair_target(online);

    let caps_expanded = view.capabilities_matrix_expanded;
    let gpu_display = daemon
        .host_gpu_name
        .as_deref()
        .unwrap_or(tr(locale, TextKey::GpuNotDetected));

    v_flex()
        .w_full()
        .gap_3()
        // 卡片 1：pico-agent 后台服务状态、修订号与启停按钮
        .child(
            section_card(cx)
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.text_primary)
                                                .child(tr(locale, TextKey::ServiceDaemonTitle)),
                                        )
                                        .child(status_pill(svc_label, svc_tone, cx))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_features(tabular_nums_features())
                                                .text_color(p.text_tertiary)
                                                .child(i18n::format_snapshot_rev(
                                                    locale,
                                                    daemon.revision,
                                                )),
                                        ),
                                )
                                .child(
                                    div().text_xs().text_color(p.text_secondary).child(svc_desc),
                                ),
                        )
                        .child(match service {
                            AgentServiceStatus::Online | AgentServiceStatus::Stopping => {
                                native_disconnect_button("btn-sys-stop-agent", p)
                                    .h(px(36.))
                                    .px_4()
                                    .rounded_full()
                                    .label(if stopping {
                                        tr(locale, TextKey::BtnStopping)
                                    } else {
                                        tr(locale, TextKey::BtnStopAgent)
                                    })
                                    .loading(stopping)
                                    .disabled(stopping || !can_stop)
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.trigger_stop_agent(cx);
                                    }))
                                    .into_any_element()
                            }
                            AgentServiceStatus::Offline
                            | AgentServiceStatus::Stopped
                            | AgentServiceStatus::Starting => {
                                native_primary_button("btn-sys-start-agent", p)
                                    .h(px(36.))
                                    .px_4()
                                    .rounded_full()
                                    .label(if starting {
                                        tr(locale, TextKey::BtnStarting)
                                    } else if has_err {
                                        tr(locale, TextKey::BtnRetryStartShort)
                                    } else {
                                        tr(locale, TextKey::BtnStartAgentShort)
                                    })
                                    .loading(starting)
                                    .disabled(starting || !can_start)
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.trigger_start_agent(cx);
                                    }))
                                    .into_any_element()
                            }
                        }),
                )
                .when_some(agent_error, |this, err| {
                    this.child(status_notice(StatusTone::Danger, err, true, cx))
                })
                .when(!has_err, |this| {
                    this.when_some(agent_notice, |inner, notice| {
                        inner.child(status_notice(
                            StatusTone::Neutral,
                            notice.to_owned(),
                            true,
                            cx,
                        ))
                    })
                }),
        )
        // 卡片 2：系统 OpenXR active_runtime.json 只读状态诊断（仅在磁盘实际指向与配置不一致时提供重写修复）
        .child(
            section_card(cx)
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(section_header(
                            tr(locale, TextKey::OpenXrCardTitle),
                            i18n::format_openxr_summary(locale, online, oxr),
                            cx,
                        ))
                        .child(status_pill(oxr_label, oxr_tone, cx)),
                )
                .child(div().text_xs().text_color(p.text_secondary).child(
                    match &oxr.active_manifest_path {
                        Some(path) => i18n::format_manifest_path(locale, path),
                        None => tr(locale, TextKey::ManifestPathMissing).to_owned(),
                    },
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(p.text_secondary)
                        .child(i18n::format_xrizer_compat_status(locale, online, oxr)),
                )
                .when_some(oxr.last_error.as_ref(), |this, err| {
                    this.child(status_banner(
                        "alert-sys-oxr-err",
                        StatusTone::Danger,
                        None,
                        i18n::format_last_switch_error(locale, err),
                        cx,
                    ))
                })
                .when_some(oxr_mismatch_repair, |this, repair_choice| {
                    let repair_btn = native_secondary_button("btn-sys-repair-oxr", p)
                        .xsmall()
                        .px_3()
                        .rounded_full()
                        .label(if view.runtime_switch_in_flight {
                            tr(locale, TextKey::BtnRepairingOpenXr)
                        } else {
                            tr(locale, TextKey::BtnRepairOpenXr)
                        })
                        .loading(view.runtime_switch_in_flight)
                        .disabled(view.runtime_switch_in_flight)
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.request_switch_openxr_runtime_choice(repair_choice, cx);
                        }))
                        .into_any_element();
                    this.child(status_banner_with_action(
                        "alert-sys-oxr-mismatch",
                        StatusTone::Warning,
                        None,
                        i18n::format_openxr_mismatch_notice(locale, oxr),
                        Some(repair_btn),
                        cx,
                    ))
                }),
        )
        // 卡片 3：可折叠展开的 HostCapabilities 完整硬件与合成器能力探测矩阵
        .child(
            section_card(cx)
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(section_header(
                            tr(locale, TextKey::CapsCardTitle),
                            i18n::format_gpu_summary(locale, gpu_display),
                            cx,
                        ))
                        .child(
                            native_secondary_button("btn-toggle-caps-matrix", p)
                                .xsmall()
                                .rounded_full()
                                .label(if caps_expanded {
                                    tr(locale, TextKey::BtnCollapseDetails)
                                } else {
                                    tr(locale, TextKey::BtnExpandMatrix)
                                })
                                .icon(
                                    Icon::new(if caps_expanded {
                                        IconName::ChevronUp
                                    } else {
                                        IconName::ChevronDown
                                    })
                                    .with_size(Size::XSmall),
                                )
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.capabilities_matrix_expanded =
                                        !view.capabilities_matrix_expanded;
                                    cx.notify();
                                })),
                        ),
                )
                .when(caps_expanded, |card| {
                    let vm = &caps.video_and_memory;
                    let dp = &caps.desktop_portal;
                    let dd = &caps.direct_display;
                    card.child(div().w_full().h(px(1.)).bg(p.divider)).child(
                        v_flex()
                            .w_full()
                            .gap_1p5()
                            .child(cap_kv_row(
                                tr(locale, TextKey::CapPrimaryVulkanGpu),
                                gpu_display.to_owned(),
                                p,
                            ))
                            .child(cap_kv_row(
                                tr(locale, TextKey::CapHwVideoBackends),
                                format_encoder_backends_for_locale(
                                    &vm.available_encoder_backends,
                                    locale,
                                ),
                                p,
                            ))
                            .child(cap_kv_row(
                                tr(locale, TextKey::CapSupportedCodecs),
                                format_supported_codecs_for_locale(&vm.supported_codecs, locale),
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapVulkanDmaBuf),
                                vm.vulkan_external_memory_dma_buf,
                                locale,
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapVulkanOpaqueFd),
                                vm.vulkan_external_memory_opaque_fd,
                                locale,
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapVulkanSyncFd),
                                vm.vulkan_external_semaphore_fd,
                                locale,
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapWaylandImageCopy),
                                dp.wayland_image_copy_capture,
                                locale,
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapWaylandWlrScreencopy),
                                dp.wayland_wlr_screencopy,
                                locale,
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapPortalScreenCast),
                                dp.screencast_monitor_source
                                    || dp.screencast_window_source
                                    || dp.screencast_virtual_source,
                                locale,
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapPortalRemoteInput),
                                dp.remote_desktop_control,
                                locale,
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapDesktopInputInjection),
                                dp.supports_desktop_input_injection(),
                                locale,
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapWaylandVirtualInput),
                                dp.wayland_virtual_pointer || dp.wayland_virtual_keyboard,
                                locale,
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapUinputFallback),
                                dp.uinput_writable,
                                locale,
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapHostInputCapture),
                                dp.supports_host_input_capture(),
                                locale,
                                p,
                            ))
                            .child(cap_kv_row(
                                tr(locale, TextKey::CapHostInputCaptureBackend),
                                i18n::format_host_input_backend_value(
                                    locale,
                                    daemon.host_input_capture.backend_name.as_deref(),
                                    dp.supports_host_input_capture(),
                                ),
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapEvdevInputCapture),
                                dp.evdev_input_capture,
                                locale,
                                p,
                            ))
                            .when(!dp.evdev_input_capture, |this| {
                                this.child(
                                    div()
                                        .w_full()
                                        .px_3()
                                        .py_2()
                                        .rounded(px(6.))
                                        .bg(p.main_bg)
                                        .text_xs()
                                        .text_color(p.text_secondary)
                                        .child(tr(locale, TextKey::CapEvdevPermissionHint)),
                                )
                            })
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapVirtualDisplay),
                                daemon.virtual_display.available,
                                locale,
                                p,
                            ))
                            .child(cap_kv_row(
                                tr(locale, TextKey::CapVirtualDisplayBackend),
                                i18n::format_virtual_display_backend_value(
                                    locale,
                                    daemon.virtual_display.backend_name.as_deref(),
                                    daemon.virtual_display.available
                                        && dp.screencast_virtual_source,
                                    daemon.virtual_display.available
                                        && dp.compositor_virtual_output_ipc,
                                ),
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapPipewireAudio),
                                dp.pipewire_audio,
                                locale,
                                p,
                            ))
                            .child(cap_bool_row(
                                tr(locale, TextKey::CapWaylandClipboard),
                                dp.wayland_clipboard,
                                locale,
                                p,
                            ))
                            .child(cap_kv_row(
                                tr(locale, TextKey::CapWaylandDrmLease),
                                if dd.wayland_drm_lease_available {
                                    i18n::format_drm_lease_available(
                                        locale,
                                        dd.leasable_connector_count,
                                    )
                                } else {
                                    tr(locale, TextKey::CapNotProvided).to_owned()
                                },
                                p,
                            )),
                    )
                }),
        )
}

fn cap_kv_row(label: &'static str, value: String, p: NativePalette) -> impl IntoElement {
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_3()
        .px_3()
        .py_1p5()
        .rounded(px(6.))
        .bg(p.main_bg)
        .child(div().text_xs().text_color(p.text_secondary).child(label))
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .font_features(tabular_nums_features())
                .text_color(p.text_primary)
                .truncate()
                .child(value),
        )
}

fn cap_bool_row(
    label: &'static str,
    ok: bool,
    locale: UiLocale,
    p: NativePalette,
) -> impl IntoElement {
    cap_kv_row(
        label,
        if ok {
            tr(locale, TextKey::CapSupported).to_owned()
        } else {
            tr(locale, TextKey::CapUnavailable).to_owned()
        },
        p,
    )
}
