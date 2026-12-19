mod agent_control;
mod connection_and_capabilities;
mod navigation_and_logs;
mod settings_form;
mod vst_and_modals;

pub const LOG_BUFFER_CAPACITY: usize = 2_000;
pub const WIRELESS_CONFIRM_TOTAL_MS: u64 = 30_000;
pub const SLIDER_DEBOUNCE_MS: u64 = 200;
pub const BITRATE_WARNING_DELAY_MS: u64 = 500;
pub const ULTRA_BITRATE_COUNTDOWN_SECS: u8 = 3;
pub const TOAST_DURATION_MS: u64 = 4_000;

pub use self::agent_control::{
    ActiveHeadsetRisk, AgentControlState, AgentLifecyclePhase, AgentNoticeKind, AgentServiceStatus,
    AgentStopConfirmState, StopAgentRiskInfo, StopCommandFailure, StopRequestOutcome,
    stop_agent_risk_summary,
};
pub use self::connection_and_capabilities::{
    CapabilityGate, DesktopPerfLinkDisplay, DisconnectControlState, HostCapabilityGates,
    LocalIpv4Interface, ManualIpConnectState, ParsedManualTarget, PcNetworkKind,
    WirelessConfirmModalView, compute_disconnect_control_for_locale, detect_pc_network_kind,
    detect_pc_network_mode_for_locale, discovered_headset_display_title_for_locale,
    enumerate_local_ipv4_interfaces, format_bitrate_kbps, format_clock_drift_ms,
    format_clock_residual_offset_ns, format_desktop_display_fps,
    format_desktop_perf_link_telemetry, format_encoder_backends_for_locale,
    format_monotonic_baseline_delta_ns, format_supported_codecs_for_locale,
    is_active_session_dp_vr, is_discovered_headset_connected, is_vr_codec_supported,
    local_interface_priority_tier, sort_local_ipv4_interfaces,
    validate_manual_ipv4_target_for_locale, vr_codec_disabled_reason_for_locale,
    vr_codec_disabled_reason_kind,
};
pub use self::navigation_and_logs::{
    InitialGuiRoute, LogSubscriptionController, LogViewerState, NavPage, SettingsSubTab,
    SystemDiagSubTab, log_level_label_for_locale, log_level_short, resolve_initial_route,
    resolve_initial_route_full, resolve_initial_route_with_caps,
    should_clear_log_subscription_notice_on_reconnect, should_expand_caps_matrix_for_initial_route,
};
pub use self::settings_form::{BitrateWarningOutcome, EditableConnectPolicy, SettingsFormState};
pub use self::vst_and_modals::{
    CloseWindowDecision, ToastNotification, TrackingMonitorSnapshot, UiModalState,
    VST_PRESET_COLORS, VstColorPickerSession, decide_window_close_action, hsv_to_rgb_unit,
    rgb_unit_to_hsv, similarity_to_tolerance_pct, smooth_pct_to_smoothness,
    smoothness_to_smooth_pct, tolerance_pct_to_similarity, vst_inline_quick_swatches,
};
