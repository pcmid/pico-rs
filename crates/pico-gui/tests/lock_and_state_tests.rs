use std::fs;
use std::sync::Arc;

use pico_gui::ipc_client::{
    ControlLinkStatus, LinkTelemetrySample, StateSnapshotEnvelope, TrackingTelemetrySample,
};
use pico_gui::lifecycle::{
    DEFAULT_WINDOW_HEIGHT_PX, DEFAULT_WINDOW_WIDTH_PX, EXIT_CODE_ALREADY_RUNNING, GuiLaunchConfig,
    GuiLockError, MAX_WINDOW_HEIGHT_PX, MAX_WINDOW_WIDTH_PX, MIN_WINDOW_HEIGHT_PX,
    MIN_WINDOW_WIDTH_PX, acquire_gui_instance_lock, parse_window_dimension_env,
    resolve_initial_page_env, resolve_initial_route_env, resolve_initial_window_size,
    runtime_dir_permissions,
};
use pico_gui::state::{
    HostCapabilityGates, LogSubscriptionController, LogViewerState, NavPage, SettingsFormState,
    SystemDiagSubTab, TrackingMonitorSnapshot, VstColorPickerSession, WirelessConfirmModalView,
    compute_disconnect_control_for_locale, discovered_headset_display_title_for_locale,
    format_clock_drift_ms, is_active_session_dp_vr, is_discovered_headset_connected,
    validate_manual_ipv4_target_for_locale,
};
use pico_ipc::IpcError;
use pico_ipc::control::{
    AudioOutputMode, AuthorizedSessionView, COLOR_MODE_NONE_LINKED_UI_GAMMA, ColorMode,
    ConnectionStateView, ControlCommand, DaemonStateView, DesktopPortalCapabilities,
    DiagnosticLogEntry, DiagnosticLogLevel, DirectDisplayCapabilities, DiscoveredHeadsetView,
    FaceTrackingPreset, HostCapabilities, OpenXrRuntimeActivationView, OpenXrRuntimeChoice,
    PendingConfirmView, StreamingSettings, TrackingTelemetryView, UiLocale, VstChromaKey,
    clamp_desktop_mipmap_bias, controller_sensitivity_ui_to_wire, friendly_headset_name,
    gamma_ui_to_wire, parse_manual_peer_endpoint, sharpen_ui_pct_to_wire,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::time::{MonotonicNs, WallUnixMs};
use pico_ipc::version::IpcVersion;

#[test]
fn gui_lock_single_instance_nonblocking_exclusive_and_0700_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime_dir = tmp.path().join("nested").join("pico-rs");
    let paths = RuntimePaths::from_dir(runtime_dir);

    // 首次获取应自动创建 0o700 目录并持有排他锁
    let guard1 = acquire_gui_instance_lock(&paths).expect("首次获取 gui.lock 必须成功");
    assert_eq!(runtime_dir_permissions(&paths).unwrap(), 0o700);
    assert_eq!(guard1.lock_path(), paths.gui_lock());
    assert!(guard1.holder_pid() > 0);

    // 并发二次抢锁必须立即被非阻塞拒绝，返回明确退出码
    let err = acquire_gui_instance_lock(&paths).expect_err("二次抢锁必须立即被拒绝");
    assert!(matches!(err, GuiLockError::AlreadyRunning { .. }));
    assert_eq!(
        err.exit_code(),
        std::process::ExitCode::from(EXIT_CODE_ALREADY_RUNNING)
    );

    // 释放首个守卫后可再次成功获锁
    drop(guard1);
    let _guard2 = acquire_gui_instance_lock(&paths).expect("释放后再次获取 gui.lock 应成功");

    // 符号链接运行时目录必须被安全校验拒绝
    let real_dir = tmp.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let link_dir = tmp.path().join("link-runtime");
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
    let symlink_paths = RuntimePaths::from_dir(link_dir);
    let symlink_err = acquire_gui_instance_lock(&symlink_paths).unwrap_err();
    assert!(matches!(
        symlink_err,
        GuiLockError::Ipc(IpcError::UnsafeRuntimeDir { .. })
    ));

    // CLI --runtime-dir 参数解析验证
    let cfg = GuiLaunchConfig::parse_from_args(["pico-gui", "--runtime-dir", "/tmp/custom-pico"])
        .unwrap();
    assert_eq!(
        cfg.resolve_runtime_paths().unwrap().base_dir(),
        std::path::Path::new("/tmp/custom-pico")
    );
}

#[test]
fn settings_19_groups_lossless_dev_flags_and_ipc_validation_conversion() {
    let mut initial = DaemonStateView::default();
    initial.streaming_settings.developer_mode = true;
    initial.streaming_settings.alpha_enabled = true;
    initial.streaming_settings.depth_enabled = true;

    let mut form = SettingsFormState::from_daemon_state(&initial);
    assert!(!form.has_pending_sync());

    // 验证 developer_mode / alpha_enabled / depth_enabled 无损保留与编辑
    let dev_off_cmd = form
        .apply_streaming_immediate(|s| s.developer_mode = false)
        .unwrap()
        .expect("关闭 developer_mode 应产出更新命令");
    assert!(matches!(
        dev_off_cmd,
        ControlCommand::UpdateStreamingSettings(ref s)
            if !s.developer_mode && s.alpha_enabled && s.depth_enabled
    ));
    assert!(
        form.draft_streaming.alpha_enabled,
        "关闭 developer_mode 绝不能抹掉 alpha_enabled"
    );
    assert!(
        form.draft_streaming.depth_enabled,
        "关闭 developer_mode 绝不能抹掉 depth_enabled"
    );

    // 在 developer_mode=false 时仍可独立编辑子开关并无损提交
    form.apply_streaming_immediate(|s| s.depth_enabled = false)
        .unwrap();
    assert!(form.draft_streaming.alpha_enabled);
    assert!(!form.draft_streaming.depth_enabled);

    form.apply_streaming_immediate(|s| s.developer_mode = true)
        .unwrap();
    assert!(form.draft_streaming.developer_mode);
    assert!(form.draft_streaming.alpha_enabled);
    assert!(!form.draft_streaming.depth_enabled);

    // 验证全部数值校验与换算 100% 复用 pico-ipc 导出函数
    assert_eq!(
        form.set_desktop_sharpen_pct(99).unwrap(),
        sharpen_ui_pct_to_wire(99).unwrap()
    );
    assert_eq!(
        form.set_desktop_sharpen_pct(41).unwrap(),
        sharpen_ui_pct_to_wire(41).unwrap()
    );
    assert!(form.set_desktop_sharpen_pct(101).is_err());

    assert_eq!(
        form.set_desktop_mipmap_bias(-2.5).unwrap(),
        clamp_desktop_mipmap_bias(-2.5).unwrap()
    );
    assert!(form.set_desktop_mipmap_bias(f64::NAN).is_err());

    assert_eq!(
        form.set_game_sharpen_pct(30).unwrap(),
        sharpen_ui_pct_to_wire(30).unwrap()
    );
    assert!(form.set_game_sharpen_pct(120).is_err());

    assert_eq!(
        form.set_game_gamma_ui(1.16, false).unwrap(),
        gamma_ui_to_wire(1.16, false).unwrap()
    );
    assert_eq!(
        form.set_game_gamma_ui(1.16, true).unwrap(),
        gamma_ui_to_wire(1.16, true).unwrap()
    );
    assert!(form.set_game_gamma_ui(1.80, false).is_err());
    assert!(form.set_game_gamma_ui(0.40, false).is_err());

    // ColorMode::None 自动联动 COLOR_MODE_NONE_LINKED_UI_GAMMA
    form.apply_streaming_immediate(|s| {
        s.game_color_mode = ColorMode::None;
        s.game_gamma_ui = COLOR_MODE_NONE_LINKED_UI_GAMMA;
    })
    .unwrap();
    assert_eq!(
        form.draft_streaming.game_gamma_ui,
        COLOR_MODE_NONE_LINKED_UI_GAMMA
    );

    assert_eq!(
        form.set_controller_sensitivity_pct(74).unwrap(),
        controller_sensitivity_ui_to_wire(74).unwrap()
    );
    assert!(form.set_controller_sensitivity_pct(101).is_err());

    // 覆盖其余全部开关与枚举，并验证 VST 10 字段色彩抠像校验（拦截非法输入）
    assert!(
        form.apply_streaming_immediate(|s| {
            s.vst_chroma_key = Some(VstChromaKey {
                enabled: true,
                similarity: 0.95,
                ..VstChromaKey::default()
            });
        })
        .is_err(),
        "超出 0..=0.6 的 similarity 必须被拦截"
    );
    assert!(
        form.apply_streaming_immediate(|s| {
            s.vst_chroma_key = Some(VstChromaKey {
                enabled: true,
                smoothness: 0.0,
                ..VstChromaKey::default()
            });
        })
        .is_err(),
        "低于 0.0001 的 smoothness 必须被拦截"
    );
    assert!(
        form.apply_streaming_immediate(|s| {
            s.vst_chroma_key = Some(VstChromaKey {
                enabled: true,
                key_color: [1.5, 0.0, 0.0],
                ..VstChromaKey::default()
            });
        })
        .is_err(),
        "超出 [0,1] 的 key_color 必须被拦截"
    );

    // 验证 VST 拾色器历史颜色压入队首并最多截断为 10 条
    let mut picker = VstColorPickerSession::open(Some(&VstChromaKey {
        enabled: true,
        similarity: 0.35,
        smoothness: 0.12,
        spill: 0.25,
        saturation_guard: 0.3,
        sv_weight: 0.6,
        transparency: 0.85,
        ..VstChromaKey::default()
    }));
    for i in 0..12u8 {
        picker.set_rgb_u8(i * 20, 255 - i * 15, (i * 11) % 255);
        let committed = picker.confirm_commit().unwrap();
        picker = VstColorPickerSession::open(Some(&committed));
    }
    let committed_final = picker.confirm_commit().unwrap();
    assert!(committed_final.history_colors.len() <= 10);

    let streaming_cmd = form
        .apply_streaming_immediate(|s| {
            s.desktop_clipboard = true;
            s.game_performance_panel = true;
            s.game_asw = true;
            s.game_super_resolution = true;
            s.game_hand_tracking = true;
            s.game_face_tracking = FaceTrackingPreset::VrcftCompat;
            s.game_auto_bitrate = false;
            s.audio_desktop_spatial_enabled = false;
            s.audio_mic_enabled = false;
            s.audio_output = AudioOutputMode::Hmd;
            s.vst_chroma_key = Some(committed_final);
        })
        .unwrap()
        .expect("合法串流修改应生成 UpdateStreamingSettings 控制命令");
    assert!(matches!(
        streaming_cmd,
        ControlCommand::UpdateStreamingSettings(_)
    ));

    // 同步编辑宿主连接策略
    let policy_cmd = form
        .apply_policy_immediate(|p| {
            p.confirm_wireless_connect = false;
            p.auto_connect = true;
            p.auto_km_reverse_control = true;
        })
        .expect("合法策略修改应生成 UpdateConnectPolicy 控制命令");
    assert!(matches!(
        policy_cmd,
        ControlCommand::UpdateConnectPolicy {
            confirm_wireless_connect: false,
            auto_connect: true,
            auto_km_reverse_control: true,
        }
    ));

    // 后台新快照到达时：存在挂起防抖写请求时不覆盖草稿；无挂起同步时自动刷新为后台最新值
    let seq = form.schedule_debounced_streaming();
    let mut remote_state = DaemonStateView::default();
    remote_state.streaming_settings.game_sharpen_pct = 55;
    form.sync_from_daemon(&remote_state);
    assert_eq!(form.draft_streaming.game_sharpen_pct, 30);
    let _ = form.consume_debounced_streaming(seq);
    assert!(!form.has_pending_sync());
    form.sync_from_daemon(&remote_state);
    assert_eq!(form.draft_streaming.game_sharpen_pct, 55);

    // 人为制造非法草稿验证 consume_debounced_streaming 兜底拦截
    form.draft_streaming = StreamingSettings {
        game_sharpen_pct: 200,
        vst_chroma_key: Some(VstChromaKey::default()),
        ..StreamingSettings::default()
    };
    let bad_seq = form.schedule_debounced_streaming();
    assert!(form.consume_debounced_streaming(bad_seq).is_err());
    assert!(form.validation_error.is_some());
}

#[test]
fn host_capabilities_dynamic_gating_adapts_without_hardcoding() {
    // 默认空能力：设置页依赖宿主的 3 项门控全部置灰且带对应语言原因
    for locale in [UiLocale::ZhCn, UiLocale::En] {
        let empty_gates =
            HostCapabilityGates::from_capabilities_for_locale(&HostCapabilities::default(), locale);
        assert!(!empty_gates.clipboard_sync.available);
        assert!(empty_gates.clipboard_sync.disabled_reason.is_some());
        assert!(!empty_gates.audio_pipeline.available);
        assert!(empty_gates.audio_pipeline.disabled_reason.is_some());
        assert!(!empty_gates.host_input_capture.available);
        assert!(empty_gates.host_input_capture.disabled_reason.is_some());
    }

    // 部分探测能力：开放剪贴板与音频，保持键鼠捕获禁用
    let partial_caps = HostCapabilities {
        desktop_portal: DesktopPortalCapabilities {
            screencast_monitor_source: true,
            evdev_input_capture: false,
            pipewire_audio: true,
            wayland_clipboard: true,
            ..DesktopPortalCapabilities::default()
        },
        direct_display: DirectDisplayCapabilities {
            wayland_drm_lease_available: true,
            leasable_connector_count: 1,
        },
        ..HostCapabilities::default()
    };
    let partial_gates =
        HostCapabilityGates::from_capabilities_for_locale(&partial_caps, UiLocale::ZhCn);
    assert!(partial_gates.clipboard_sync.available);
    assert!(partial_gates.audio_pipeline.available);
    assert!(!partial_gates.host_input_capture.available);
    assert!(partial_gates.host_input_capture.disabled_reason.is_some());
    assert!(partial_caps.desktop_portal.screencast_monitor_source);
    assert!(
        partial_caps.direct_display.wayland_drm_lease_available
            && partial_caps.direct_display.leasable_connector_count > 0
    );

    // Linux evdev 输入设备读权限就绪后开放 host_input_capture
    let wayland_native_caps = HostCapabilities {
        desktop_portal: DesktopPortalCapabilities {
            wayland_image_copy_capture: true,
            wayland_virtual_pointer: true,
            wayland_virtual_keyboard: true,
            evdev_input_capture: true,
            uinput_writable: true,
            screencast_virtual_source: false,
            compositor_virtual_output_ipc: false,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    let wayland_gates =
        HostCapabilityGates::from_capabilities_for_locale(&wayland_native_caps, UiLocale::ZhCn);
    assert!(wayland_gates.host_input_capture.available);
    assert!(wayland_gates.host_input_capture.disabled_reason.is_none());
    assert!(
        wayland_native_caps
            .desktop_portal
            .supports_desktop_input_injection()
    );
    assert!(
        !wayland_native_caps
            .desktop_portal
            .supports_virtual_display()
    );
}

#[test]
fn wireless_confirm_countdown_disconnect_keepalive_and_manual_ip_validation() {
    let t0 = MonotonicNs::from_raw_ns(10_000_000_000);
    let pending_state = DaemonStateView {
        connection_state: ConnectionStateView::AwaitingWirelessConfirm(PendingConfirmView {
            request_token: 77,
            hmd_name: "PICO Space Pro".to_owned(),
            peer_ip: "192.168.51.16".to_owned(),
            remaining_ms: 24_500,
        }),
        disconnect_enabled: true,
        ..DaemonStateView::default()
    };
    let env = StateSnapshotEnvelope {
        state: Arc::new(pending_state.clone()),
        observed_at: t0,
    };

    let m0 = WirelessConfirmModalView::from_snapshot(&env, t0).unwrap();
    assert_eq!(m0.remaining_ms, 24_500);
    assert_eq!(m0.remaining_secs, 25);
    assert_eq!(
        m0.accept_command(),
        ControlCommand::RespondWirelessConfirm {
            request_token: 77,
            accept: true,
        }
    );
    assert_eq!(
        m0.reject_command(),
        ControlCommand::RespondWirelessConfirm {
            request_token: 77,
            accept: false,
        }
    );

    // 经过 10 秒后倒计时精准递减至 14.5 秒（展示 15 秒）
    let t10 = t0.saturating_add_ns(10_000_000_000);
    let m10 = WirelessConfirmModalView::from_snapshot(&env, t10).unwrap();
    assert_eq!(m10.remaining_ms, 14_500);
    assert_eq!(m10.remaining_secs, 15);

    // 超时后归零不回绕
    let t40 = t0.saturating_add_ns(40_000_000_000);
    let m40 = WirelessConfirmModalView::from_snapshot(&env, t40).unwrap();
    assert_eq!(m40.remaining_ms, 0);
    assert_eq!(m40.remaining_secs, 0);

    // 断开按钮：在线且授权 / 等待确认时启用；空闲保活期(Ch1Idle)、未连接或离线时置灰禁用
    let online_link = ControlLinkStatus::Connected {
        negotiated_version: IpcVersion::CURRENT,
    };
    let offline_link = ControlLinkStatus::OfflineReconnecting {
        attempt: 2,
        next_retry_ms: 600,
        last_error: "Connection refused".to_owned(),
    };

    assert!(
        compute_disconnect_control_for_locale(&online_link, &pending_state, UiLocale::ZhCn).enabled
    );
    assert!(
        !compute_disconnect_control_for_locale(&offline_link, &pending_state, UiLocale::ZhCn)
            .enabled
    );

    let idle_state = DaemonStateView {
        connection_state: ConnectionStateView::Ch1Idle,
        disconnect_enabled: false,
        ..DaemonStateView::default()
    };
    let idle_ctrl =
        compute_disconnect_control_for_locale(&online_link, &idle_state, UiLocale::ZhCn);
    assert!(!idle_ctrl.enabled);
    assert!(idle_ctrl.hint.contains("空闲保活"));

    let auth_state = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO 4 Ultra".to_owned(),
            peer_ip: "192.168.51.20".to_owned(),
            hmd_battery_percent: Some(88),
            left_controller_battery_percent: Some(74),
            right_controller_battery_percent: Some(79),
            is_dp_vr: false,
        }),
        disconnect_enabled: true,
        ..DaemonStateView::default()
    };
    assert!(
        compute_disconnect_control_for_locale(&online_link, &auth_state, UiLocale::ZhCn).enabled
    );
    assert!(
        !compute_disconnect_control_for_locale(&offline_link, &auth_state, UiLocale::ZhCn).enabled
    );

    // 手动 IPv4 输入校验直接与 pico_ipc::control::parse_manual_peer_endpoint 一致
    let ok_ip = validate_manual_ipv4_target_for_locale(" 192.168.51.16 ", UiLocale::ZhCn).unwrap();
    assert_eq!(ok_ip.peer_ip, "192.168.51.16");
    assert_eq!(ok_ip.peer_port, None);
    assert_eq!(
        parse_manual_peer_endpoint(" 192.168.51.16 ").unwrap().1,
        ok_ip.peer_port
    );

    let ok_ip_port =
        validate_manual_ipv4_target_for_locale("10.0.0.10:33263", UiLocale::ZhCn).unwrap();
    assert_eq!(ok_ip_port.peer_ip, "10.0.0.10");
    assert_eq!(ok_ip_port.peer_port, Some(33263));

    for bad in [
        "",
        "192.168.1.1:",
        "192.168.1.1:0",
        "192.168.1.1:70000",
        "[::1]:52766",
        "invalid-host",
    ] {
        assert!(validate_manual_ipv4_target_for_locale(bad, UiLocale::ZhCn).is_err());
        assert!(validate_manual_ipv4_target_for_locale(bad, UiLocale::En).is_err());
    }
}

#[test]
fn tracking_monitor_and_openxr_runtime_activation_view() {
    let daemon = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO Space Pro".to_owned(),
            peer_ip: "192.168.51.16".to_owned(),
            hmd_battery_percent: Some(82),
            left_controller_battery_percent: Some(66),
            right_controller_battery_percent: None,
            is_dp_vr: false,
        }),
        openxr_active_sessions: 1,
        openxr_runtime: OpenXrRuntimeActivationView {
            is_pico_active: false,
            is_steamvr_active: true,
            preferred_runtime: Some(OpenXrRuntimeChoice::SteamXr),
            active_manifest_path: Some("/etc/xdg/openxr/1/active_runtime.json".to_owned()),
            can_rollback: true,
            last_error: None,
            ..OpenXrRuntimeActivationView::default()
        },
        ..DaemonStateView::default()
    };

    let live_tracking = TrackingTelemetrySample {
        timestamp: WallUnixMs::now(),
        telemetry: TrackingTelemetryView {
            session_generation: 5,
            hmd_online: true,
            hmd_position: [0.12, 1.65, -0.30],
            hmd_orientation: [0.0, 0.0, 0.0, 1.0],
            left_controller_online: true,
            right_controller_online: true,
            tracking_hz: 90.0,
            published_pose_count: 1200,
            rtt_us: 3_250,
            ntp_offset_ns: 490_000_000_000,
            aligned_offset_ns: 489_999_920_000,
            residual_offset_ns: 80_000,
            clock_synced: true,
            clock_drift_ns: -1_500_000,
            hand_tracking_active: true,
            eye_tracking_active: true,
            face_tracking_active: true,
        },
    };
    let live_link = LinkTelemetrySample {
        timestamp: WallUnixMs::now(),
        rtt_us: 4_000,
        rx_kbps: 145_000,
    };

    let snap = TrackingMonitorSnapshot::build(&daemon, Some(&live_tracking), Some(live_link), true);
    assert_eq!(snap.telemetry.session_generation, 5);
    assert_eq!(snap.telemetry.published_pose_count, 1200);
    assert!((snap.telemetry.tracking_hz - 90.0).abs() < 0.01);
    assert!((snap.rtt_ms.unwrap() - 3.25).abs() < 0.01);
    assert!((snap.clock_drift_ms.unwrap() - (-1.5)).abs() < 0.01);
    assert_eq!(snap.rx_kbps, Some(145_000));
    assert_eq!(snap.hmd_battery_percent, Some(82));
    assert!(snap.telemetry.left_controller_online);
    assert!(snap.telemetry.right_controller_online);
    assert!(snap.telemetry.hand_tracking_active);
    assert!(snap.telemetry.eye_tracking_active);
    assert_eq!(
        snap.openxr_runtime.effective_active_or_preferred(),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
}

#[test]
fn log_subscription_controller_and_viewer_filtering() {
    let mut sub = LogSubscriptionController::default();
    assert_eq!(sub.active_subscription_level(), DiagnosticLogLevel::Warn);

    // 切到系统与诊断 -> 诊断日志但未手动选择 Debug/Trace 时不自动提级
    assert_eq!(sub.switch_page(NavPage::SystemDiag), None);
    assert_eq!(
        sub.switch_diag_sub_tab(SystemDiagSubTab::DiagnosticLogs),
        None
    );
    assert_eq!(sub.active_subscription_level(), DiagnosticLogLevel::Warn);

    // 主动选 Debug / Trace 时提级
    assert_eq!(
        sub.select_log_level(DiagnosticLogLevel::Debug),
        Some(DiagnosticLogLevel::Debug)
    );
    assert_eq!(
        sub.select_log_level(DiagnosticLogLevel::Trace),
        Some(DiagnosticLogLevel::Trace)
    );

    // 离开诊断日志页立即恢复 Warn
    assert_eq!(
        sub.switch_page(NavPage::Settings),
        Some(DiagnosticLogLevel::Warn)
    );
    assert_eq!(sub.active_subscription_level(), DiagnosticLogLevel::Warn);

    // 重回诊断日志子视图提级到 Debug 后点击重置筛选也立即恢复 Warn
    assert_eq!(sub.switch_page(NavPage::SystemDiag), None);
    assert_eq!(
        sub.switch_diag_sub_tab(SystemDiagSubTab::DiagnosticLogs),
        None
    );
    assert_eq!(
        sub.select_log_level(DiagnosticLogLevel::Debug),
        Some(DiagnosticLogLevel::Debug)
    );
    assert_eq!(sub.reset_filter(), Some(DiagnosticLogLevel::Warn));

    // 日志检索与丢弃计数验证（内部使用 DiagnosticLogLevel::allows）
    let mut viewer = LogViewerState::with_capacity(5);
    viewer.filter_level = DiagnosticLogLevel::Debug;
    viewer.ingest_batch(
        17,
        vec![
            DiagnosticLogEntry {
                timestamp: WallUnixMs::from_raw_ms(1000),
                level: DiagnosticLogLevel::Debug,
                target: "pico_agent::net".to_owned(),
                message: "TCP 握手开始".to_owned(),
            },
            DiagnosticLogEntry {
                timestamp: WallUnixMs::from_raw_ms(1001),
                level: DiagnosticLogLevel::Warn,
                target: "pico_agent::audio".to_owned(),
                message: "音频缓冲抖动".to_owned(),
            },
            DiagnosticLogEntry {
                timestamp: WallUnixMs::from_raw_ms(1002),
                level: DiagnosticLogLevel::Error,
                target: "pico_agent::net".to_owned(),
                message: "对端超时断开".to_owned(),
            },
        ],
    );
    viewer.add_client_dropped(5);
    assert_eq!(viewer.total_dropped_logs(), 22);

    viewer.search_query = "NET".to_owned();
    assert_eq!(viewer.filtered_entries().len(), 2);

    viewer.filter_level = DiagnosticLogLevel::Error;
    assert_eq!(viewer.filtered_entries().len(), 1);
    assert_eq!(viewer.filtered_entries()[0].message, "对端超时断开");

    viewer.clear();
    assert_eq!(viewer.total_entries(), 0);
    assert_eq!(viewer.total_dropped_logs(), 0);
}

#[test]
fn settings_gamma_wire_preview_tracks_active_session_dp_vr_not_host_drm_lease_capability() {
    let caps_with_drm_lease = HostCapabilities {
        direct_display: DirectDisplayCapabilities {
            wayland_drm_lease_available: true,
            leasable_connector_count: 2,
        },
        ..HostCapabilities::default()
    };

    // 1) 宿主机具备 DRM Lease 能力但当前未连接：必须按无线串流 0.9 * ui 换算
    let disconnected = DaemonStateView {
        connection_state: ConnectionStateView::Disconnected,
        host_capabilities: caps_with_drm_lease.clone(),
        ..DaemonStateView::default()
    };
    assert!(
        disconnected
            .host_capabilities
            .direct_display
            .wayland_drm_lease_available
    );
    assert!(!is_active_session_dp_vr(&disconnected));

    let mut form = SettingsFormState::from_daemon_state(&disconnected);
    assert_eq!(
        form.set_game_gamma_ui(1.20, is_active_session_dp_vr(&disconnected))
            .unwrap(),
        gamma_ui_to_wire(1.20, false).unwrap()
    );

    // 2) 宿主机具备 DRM Lease 能力且当前为无线已授权会话（is_dp_vr = false）：仍按无线 0.9 * ui 换算
    let wireless_authorized = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO 4 Ultra".to_owned(),
            peer_ip: "192.168.51.20".to_owned(),
            hmd_battery_percent: Some(90),
            left_controller_battery_percent: None,
            right_controller_battery_percent: None,
            is_dp_vr: false,
        }),
        host_capabilities: caps_with_drm_lease.clone(),
        ..DaemonStateView::default()
    };
    assert!(!is_active_session_dp_vr(&wireless_authorized));
    assert_eq!(
        form.set_game_gamma_ui(1.20, is_active_session_dp_vr(&wireless_authorized))
            .unwrap(),
        gamma_ui_to_wire(1.20, false).unwrap()
    );

    // 3) 仅当当前活跃会话真实处于有线 DP-VR（is_dp_vr = true）时，才按 1.0 * ui 换算
    let dp_vr_authorized = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO Space Pro".to_owned(),
            peer_ip: "127.0.0.1".to_owned(),
            hmd_battery_percent: Some(100),
            left_controller_battery_percent: None,
            right_controller_battery_percent: None,
            is_dp_vr: true,
        }),
        host_capabilities: caps_with_drm_lease,
        ..DaemonStateView::default()
    };
    assert!(is_active_session_dp_vr(&dp_vr_authorized));
    assert_eq!(
        form.set_game_gamma_ui(1.20, is_active_session_dp_vr(&dp_vr_authorized))
            .unwrap(),
        gamma_ui_to_wire(1.20, true).unwrap()
    );
}

#[test]
fn tracking_monitor_handles_unsynced_clock_drift_and_zero_rx_kbps_gating() {
    let daemon = DaemonStateView::default();

    // 1) 未同步且无活跃推流（或收到清零 LinkTelemetry）：时钟漂移、RTT 与接收码率均为 None（界面显示 —）
    let unsynced_tracking = TrackingTelemetrySample {
        timestamp: WallUnixMs::now(),
        telemetry: TrackingTelemetryView {
            session_generation: 1,
            tracking_hz: 0.0,
            rtt_us: 0,
            ntp_offset_ns: 999_000_000_000,
            clock_synced: false,
            clock_drift_ns: 0,
            ..TrackingTelemetryView::default()
        },
    };
    let zero_link = LinkTelemetrySample {
        timestamp: WallUnixMs::now(),
        rtt_us: 0,
        rx_kbps: 0,
    };
    let snap_idle =
        TrackingMonitorSnapshot::build(&daemon, Some(&unsynced_tracking), Some(zero_link), true);
    assert_eq!(snap_idle.clock_drift_ms, None);
    assert_eq!(snap_idle.rtt_ms, None);
    assert_eq!(snap_idle.rx_kbps, None);
    assert_eq!(snap_idle.telemetry.tracking_hz, 0.0);

    // 2) 首包同步完成（基线漂移 0）+ 仅 TrackingTelemetry 携带 RTT：RTT 正常展示，漂移格式化为 "0.00 ms"
    let first_sync = TrackingTelemetrySample {
        timestamp: WallUnixMs::now(),
        telemetry: TrackingTelemetryView {
            session_generation: 1,
            tracking_hz: 0.0,
            rtt_us: 4_340,
            ntp_offset_ns: 120_000_000_000,
            clock_synced: true,
            clock_drift_ns: 0,
            ..TrackingTelemetryView::default()
        },
    };
    let snap_first = TrackingMonitorSnapshot::build(&daemon, Some(&first_sync), None, true);
    assert!((snap_first.rtt_ms.unwrap() - 4.34).abs() < 0.001);
    assert_eq!(snap_first.clock_drift_ms, Some(0.0));
    assert_eq!(
        format_clock_drift_ms(snap_first.clock_drift_ms.unwrap()),
        "0.00 ms"
    );
    assert_eq!(format_clock_drift_ms(-0.001), "0.00 ms");
    assert_eq!(format_clock_drift_ms(0.42), "+0.42 ms");
    assert_eq!(format_clock_drift_ms(-1.5), "-1.50 ms");
    assert_eq!(snap_first.rx_kbps, None);
}

#[test]
fn discovered_headset_title_fallback_and_connected_matching() {
    assert_eq!(friendly_headset_name("swan"), "PICO Space Pro");

    let named = DiscoveredHeadsetView {
        service_id: "hmd_test0001".to_owned(),
        display_name: Some("PICO Space Pro".to_owned()),
        peer_ip: "192.168.51.16".to_owned(),
        tcp_port: 33263,
        last_seen: WallUnixMs::now(),
    };
    let unnamed_with_sid = DiscoveredHeadsetView {
        service_id: "hmd_test0002".to_owned(),
        display_name: None,
        peer_ip: "192.168.51.17".to_owned(),
        tcp_port: 33263,
        last_seen: WallUnixMs::now(),
    };
    let unnamed_empty_sid = DiscoveredHeadsetView {
        service_id: "   ".to_owned(),
        display_name: Some("  ".to_owned()),
        peer_ip: "192.168.51.18".to_owned(),
        tcp_port: 33263,
        last_seen: WallUnixMs::now(),
    };

    assert_eq!(
        discovered_headset_display_title_for_locale(&named, UiLocale::ZhCn),
        "PICO Space Pro"
    );
    assert_eq!(
        discovered_headset_display_title_for_locale(&unnamed_with_sid, UiLocale::ZhCn),
        "PICO 头显 (hmd_test0002)"
    );
    assert!(
        !discovered_headset_display_title_for_locale(&unnamed_with_sid, UiLocale::ZhCn)
            .contains("未命名头显")
    );
    assert_eq!(
        discovered_headset_display_title_for_locale(&unnamed_empty_sid, UiLocale::ZhCn),
        "PICO 头显"
    );
    assert_eq!(
        discovered_headset_display_title_for_locale(&unnamed_empty_sid, UiLocale::En),
        "PICO Headset"
    );

    let authorized = ConnectionStateView::Authorized(AuthorizedSessionView {
        hmd_name: "PICO Space Pro".to_owned(),
        peer_ip: "192.168.51.16".to_owned(),
        hmd_battery_percent: Some(100),
        left_controller_battery_percent: None,
        right_controller_battery_percent: None,
        is_dp_vr: false,
    });
    assert!(is_discovered_headset_connected(&named, &authorized));
    assert!(!is_discovered_headset_connected(
        &unnamed_with_sid,
        &authorized
    ));
    assert!(!is_discovered_headset_connected(
        &named,
        &ConnectionStateView::Ch1Idle
    ));
    assert!(!is_discovered_headset_connected(
        &named,
        &ConnectionStateView::Disconnected
    ));
}

#[test]
fn tracking_monitor_snapshot_resets_to_offline_empty_state_when_service_offline() {
    let daemon = DaemonStateView {
        connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
            hmd_name: "PICO Space Pro".to_owned(),
            peer_ip: "192.168.51.16".to_owned(),
            hmd_battery_percent: Some(88),
            left_controller_battery_percent: Some(71),
            right_controller_battery_percent: Some(69),
            is_dp_vr: false,
        }),
        openxr_active_sessions: 2,
        openxr_runtime: OpenXrRuntimeActivationView {
            is_pico_active: true,
            is_steamvr_active: false,
            preferred_runtime: Some(OpenXrRuntimeChoice::OpenXr),
            active_manifest_path: Some("/tmp/pico_active_runtime.json".to_owned()),
            can_rollback: true,
            last_error: None,
            ..OpenXrRuntimeActivationView::default()
        },
        tracking_telemetry: TrackingTelemetryView {
            session_generation: 9,
            hmd_online: true,
            hmd_position: [0.3, 1.6, -0.2],
            hmd_orientation: [0.0, 0.0, 0.0, 1.0],
            left_controller_online: true,
            right_controller_online: true,
            tracking_hz: 90.0,
            published_pose_count: 4_567,
            rtt_us: 3_400,
            ntp_offset_ns: 120_000_000,
            aligned_offset_ns: 119_980_000,
            residual_offset_ns: 20_000,
            clock_synced: true,
            clock_drift_ns: 350_000,
            hand_tracking_active: true,
            eye_tracking_active: true,
            face_tracking_active: false,
        },
        ..DaemonStateView::default()
    };
    let live_tracking = TrackingTelemetrySample {
        timestamp: WallUnixMs::now(),
        telemetry: daemon.tracking_telemetry.clone(),
    };
    let live_link = LinkTelemetrySample {
        timestamp: WallUnixMs::now(),
        rtt_us: 3_400,
        rx_kbps: 150_000,
    };

    // 在线态应正常呈现全部实时遥测与电量
    let online_snap =
        TrackingMonitorSnapshot::build(&daemon, Some(&live_tracking), Some(live_link), true);
    assert_eq!(online_snap.telemetry.published_pose_count, 4_567);
    assert!((online_snap.telemetry.tracking_hz - 90.0).abs() < 0.01);
    assert!(online_snap.rtt_ms.is_some());
    assert!(online_snap.clock_drift_ms.is_some());
    assert_eq!(online_snap.rx_kbps, Some(150_000));
    assert_eq!(online_snap.hmd_battery_percent, Some(88));

    // 停服或离线态（!service.is_online()）：绝不展示旧快照或旧通道中的残留遥测，仅保留静态 OpenXR 清单路径
    let offline_snap =
        TrackingMonitorSnapshot::build(&daemon, Some(&live_tracking), Some(live_link), false);
    assert_eq!(offline_snap.telemetry, TrackingTelemetryView::default());
    assert_eq!(offline_snap.telemetry.tracking_hz, 0.0);
    assert_eq!(offline_snap.telemetry.published_pose_count, 0);
    assert!(!offline_snap.telemetry.hmd_online);
    assert!(!offline_snap.telemetry.left_controller_online);
    assert!(!offline_snap.telemetry.right_controller_online);
    assert!(!offline_snap.telemetry.hand_tracking_active);
    assert!(!offline_snap.telemetry.eye_tracking_active);
    assert!(!offline_snap.telemetry.clock_synced);
    assert_eq!(offline_snap.rtt_ms, None);
    assert_eq!(offline_snap.clock_drift_ms, None);
    assert_eq!(offline_snap.rx_kbps, None);
    assert_eq!(offline_snap.hmd_battery_percent, None);
    assert_eq!(
        offline_snap.openxr_runtime.active_manifest_path.as_deref(),
        Some("/tmp/pico_active_runtime.json")
    );
}

#[test]
fn window_dimension_and_initial_page_env_parsing_rejects_non_finite_and_non_positive() {
    // 非法/非有限/非正输入一律回退默认值
    let invalid_inputs = [
        None,
        Some(""),
        Some("   "),
        Some("abc"),
        Some("NaN"),
        Some("nan"),
        Some("inf"),
        Some("+inf"),
        Some("-inf"),
        Some("infinity"),
        Some("-infinity"),
        Some("0"),
        Some("-0.0"),
        Some("-100"),
    ];
    for raw in invalid_inputs {
        let w = parse_window_dimension_env(
            raw,
            MIN_WINDOW_WIDTH_PX,
            MAX_WINDOW_WIDTH_PX,
            DEFAULT_WINDOW_WIDTH_PX,
        );
        assert!(w.is_finite());
        assert_eq!(w, DEFAULT_WINDOW_WIDTH_PX, "非法宽度 {raw:?} 应回退默认值");

        let h = parse_window_dimension_env(
            raw,
            MIN_WINDOW_HEIGHT_PX,
            MAX_WINDOW_HEIGHT_PX,
            DEFAULT_WINDOW_HEIGHT_PX,
        );
        assert!(h.is_finite());
        assert_eq!(h, DEFAULT_WINDOW_HEIGHT_PX, "非法高度 {raw:?} 应回退默认值");
    }

    // 越界正有限值安全裁剪到合法区间
    assert_eq!(
        resolve_initial_window_size(Some("320"), Some("240")),
        (MIN_WINDOW_WIDTH_PX, MIN_WINDOW_HEIGHT_PX)
    );
    assert_eq!(
        resolve_initial_window_size(Some("7680"), Some("4320")),
        (MAX_WINDOW_WIDTH_PX, MAX_WINDOW_HEIGHT_PX)
    );
    assert_eq!(
        resolve_initial_window_size(Some(" 1520.5 "), Some(" 880 ")),
        (1520.5, 880.0)
    );
    assert_eq!(
        resolve_initial_window_size(Some("NaN"), Some("inf")),
        (DEFAULT_WINDOW_WIDTH_PX, DEFAULT_WINDOW_HEIGHT_PX)
    );

    // 初始页面环境变量解析（兼容旧名 + 方案 B 新路由）
    assert_eq!(resolve_initial_page_env(None), None);
    assert_eq!(resolve_initial_page_env(Some("")), None);
    assert_eq!(resolve_initial_page_env(Some("unknown")), None);
    assert_eq!(
        resolve_initial_page_env(Some(" CONNECTION ")),
        Some(NavPage::Device)
    );
    assert_eq!(
        resolve_initial_page_env(Some("device")),
        Some(NavPage::Device)
    );
    assert_eq!(
        resolve_initial_page_env(Some("settings")),
        Some(NavPage::Settings)
    );
    assert_eq!(
        resolve_initial_page_env(Some("support")),
        Some(NavPage::Support)
    );
    assert_eq!(
        resolve_initial_route_env(Some("tracking")),
        Some((NavPage::SystemDiag, Some(SystemDiagSubTab::TrackingLink)))
    );
    assert_eq!(
        resolve_initial_route_env(Some("logs")),
        Some((NavPage::SystemDiag, Some(SystemDiagSubTab::DiagnosticLogs)))
    );
    assert_eq!(
        resolve_initial_route_env(Some("system")),
        Some((NavPage::SystemDiag, Some(SystemDiagSubTab::ServiceHardware)))
    );
}
