//! Compile-time exhaustive, zero-dependency i18n module for `pico-gui`.
//!
//! All user-facing strings in `pico-gui` are defined here with both Simplified Chinese
//! (`UiLocale::ZhCn`) and English (`UiLocale::En`) translations.

mod format_telemetry_and_errors;
mod format_ui_and_openxr;
mod labels_and_errors;
mod text_keys;

pub use self::format_telemetry_and_errors::{
    format_abr_status_summary, format_desktop_fps_badge, format_disconnect_err,
    format_discovered_headset_fallback, format_docs_dir_open_err_toast,
    format_docs_dir_opened_toast, format_drm_lease_available, format_gpu_summary,
    format_hmd_pose_title, format_host_input_backend_name, format_host_input_backend_value,
    format_log_export_err_toast, format_log_exported_toast, format_log_level_switch_err,
    format_logs_count_hint, format_logs_drop_banner_body, format_logs_sub_badge,
    format_manual_probe_err, format_manual_probe_sent, format_monotonic_baseline_aligned_notice,
    format_policy_update_err, format_pose_orientation, format_pose_position,
    format_resolution_coded, format_save_language_pref_err, format_save_tray_pref_err,
    format_settings_apply_err, format_settings_validation_err, format_stop_agent_err,
    format_stream_card_subtitle, format_stream_fps_summary, format_target_pushed_frames,
    format_tracking_card_subtitle, format_tracking_live_badge, format_udp_probe_stats,
    format_virtual_display_backend_value, format_vst_param_invalid, format_wifi_signal_strength,
    format_wireless_confirm_action_err,
};
pub use self::format_ui_and_openxr::{
    format_app_version_badge, format_bitrate_recommended_chip, format_bitrate_subtitle,
    format_current_direct_endpoint, format_disabled_reason, format_discovered_devices_count,
    format_docs_dir_label, format_dp_connect_m3_note, format_got_it_countdown,
    format_high_bitrate_body, format_high_quality_body, format_lab_dp_pcvr_sub,
    format_last_switch_error, format_log_export_desc, format_manifest_path, format_nic_kind,
    format_openxr_dropdown_trigger_label, format_openxr_failed_body, format_openxr_mismatch_notice,
    format_openxr_summary, format_remaining_secs, format_snapshot_rev, format_submit_failed,
    format_ultra_bitrate_body, format_wireless_connect_body, format_xrizer_compat_status,
};
pub use self::labels_and_errors::{
    CapabilityMissingReason, VrCodecDisabledReason, active_streaming_mode_label,
    agent_launch_error_message, agent_notice_message, audio_output_label,
    capability_disabled_reason, color_mode_label, control_client_error_message,
    face_tracking_label, face_tracking_subtitle, language_pref_label, localize_openxr_error_detail,
    log_level_label, manual_peer_error_message, nav_page_title, pc_network_mode_label,
    runtime_choice_label, settings_sub_tab_title, stop_agent_risk_lines, system_diag_sub_tab_title,
    vr_codec_disabled_reason_detail, vr_resolution_gpu_subtitle, vr_resolution_label,
};
pub use self::text_keys::{ALL_TEXT_KEYS, TextKey, tr};
