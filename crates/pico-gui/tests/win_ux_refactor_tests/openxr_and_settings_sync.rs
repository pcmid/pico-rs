use std::fs;

use pico_gui::i18n::{self};
use pico_gui::ipc_client::ControlClientError;
use pico_gui::state::SettingsFormState;
use pico_ipc::control::{
    AudioOutputMode, ColorMode, ControlCommand, DaemonStateView, OpenXrRuntimeActivationView,
    OpenXrRuntimeChoice, UiLocale,
};

use super::harness::{read_module_sources, read_ui_mod_sources};

#[test]
fn openxr_steamvr_disabled_gating_and_chinese_error_localization() {
    // 1) 只要无可回滚 SteamVR / 原始配置（can_rollback == false），无论当前是否已激活 PICO XR，
    //    SteamVR 选项均统一置灰禁用，PICO XR 保持可选；can_rollback == true 时 SteamVR 正常可点
    let no_rollback = OpenXrRuntimeActivationView {
        can_rollback: false,
        ..OpenXrRuntimeActivationView::default()
    };
    let with_rollback = OpenXrRuntimeActivationView {
        can_rollback: true,
        ..OpenXrRuntimeActivationView::default()
    };
    assert!(no_rollback.is_choice_disabled(OpenXrRuntimeChoice::SteamXr));
    assert!(!no_rollback.is_choice_disabled(OpenXrRuntimeChoice::OpenXr));
    assert!(!with_rollback.is_choice_disabled(OpenXrRuntimeChoice::SteamXr));
    assert!(!with_rollback.is_choice_disabled(OpenXrRuntimeChoice::OpenXr));

    // 2) OpenXR 运行时切换失败报错（含 SetSystemOpenXrRuntime 与 UpdateStreamingSettings 两路前缀）
    //    在简体中文模式下全部翻译为自然中文，不再裸露英文原文或双重前缀
    for raw_err in [
        "OpenXR runtime validation failed: SteamVR OpenXR manifest path is not configured",
        "failed to switch OpenXR runtime and rolled back: OpenXR runtime validation failed: SteamVR OpenXR manifest path is not configured",
        "OpenXR runtime validation failed: SteamVR OpenXR runtime not detected and no previous active_runtime.json available to restore",
        "failed to switch OpenXR runtime and rolled back: OpenXR runtime validation failed: SteamVR OpenXR runtime not detected",
        "OpenXR runtime validation failed: SteamVR OpenXR manifest does not exist: /tmp/steamxr_linux64.json",
        "OpenXR runtime validation failed: OpenXR shared library does not exist: /tmp/vrclient.so",
        "OpenXR runtime validation failed: manifest library_path mismatch: expected /a.so, got /b.so",
        "OpenXR manifest JSON validation failed: EOF while parsing a value at line 1 column 0",
        "OpenXR runtime I/O error: Permission denied (os error 13)",
    ] {
        let client_err = ControlClientError::ServerRejected(raw_err.to_owned());
        let zh_detail = i18n::control_client_error_message(UiLocale::ZhCn, &client_err);
        let zh_modal = i18n::format_openxr_failed_body(UiLocale::ZhCn, &zh_detail);
        let zh_apply = i18n::format_settings_apply_err(UiLocale::ZhCn, &zh_detail);
        let zh_last = i18n::format_last_switch_error(UiLocale::ZhCn, raw_err);
        for rendered in [&zh_detail, &zh_modal, &zh_apply, &zh_last] {
            assert!(
                !rendered.contains("OpenXR runtime validation failed"),
                "Chinese OpenXR error must not leak raw English prefix: {rendered}"
            );
            assert!(
                !rendered.contains("failed to switch OpenXR runtime"),
                "Chinese OpenXR error must not leak UpdateStreamingSettings English wrapper: {rendered}"
            );
            assert!(
                !rendered.contains("SteamVR OpenXR manifest path is not configured"),
                "Chinese OpenXR error must not leak raw English message: {rendered}"
            );
            assert!(
                !rendered.contains("后台拒绝请求："),
                "Chinese OpenXR error must not wrap raw OpenXR error with redundant rejection prefix: {rendered}"
            );
        }
        let en_modal = i18n::format_openxr_failed_body(UiLocale::En, raw_err);
        assert!(
            !pico_ipc::control::contains_cjk(&en_modal),
            "English OpenXR modal error must contain zero CJK: {en_modal}"
        );
    }
}

#[test]
fn openxr_readonly_diagnostics_mismatch_repair_and_disabled_selection_guardrails() {
    use std::path::Path;

    let oxr_view = |is_pico_active: bool,
                    is_steamvr_active: bool,
                    preferred_runtime: Option<OpenXrRuntimeChoice>,
                    can_rollback: bool| OpenXrRuntimeActivationView {
        is_pico_active,
        is_steamvr_active,
        preferred_runtime,
        active_manifest_path: None,
        can_rollback,
        last_error: None,
        ..OpenXrRuntimeActivationView::default()
    };

    // 1) 无 SteamVR（can_rollback == false）且尚未配置（preferred_runtime == None）或偏好被禁用 SteamXr 时：
    //    被置灰禁用的 SteamVR 行绝不带勾选标记，触发器与诊断摘要在未激活 PICO XR 时显示「未设置 / Not Set」
    let unconfigured_no_steam = oxr_view(false, false, None, false);
    assert!(!unconfigured_no_steam.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert!(!unconfigured_no_steam.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr));
    assert!(unconfigured_no_steam.is_unconfigured_display(true));
    assert_eq!(
        i18n::format_openxr_dropdown_trigger_label(UiLocale::ZhCn, true, &unconfigured_no_steam),
        "未设置"
    );
    assert_eq!(
        i18n::format_openxr_dropdown_trigger_label(UiLocale::En, true, &unconfigured_no_steam),
        "Not Set"
    );
    assert_eq!(
        i18n::format_openxr_summary(UiLocale::ZhCn, true, &unconfigured_no_steam),
        "当前默认选项：未设置 · 支持一键回滚：否"
    );
    assert_eq!(
        i18n::format_openxr_summary(UiLocale::En, true, &unconfigured_no_steam),
        "Current default: Not Set · Rollback available: No"
    );

    // 1b) 本机已安装 SteamVR（can_rollback == true），但磁盘 active_runtime.json 缺失或指向第三方（如 Monado），
    //     且用户从未显式落盘指定过 OpenXR 运行时（preferred_runtime == None）：
    //     触发器与诊断摘要统一展示「未设置 / Not Set」，下拉两项均不打勾，且诊断卡片绝不误报不一致！
    let unconfigured_with_steam_installed = oxr_view(false, false, None, true);
    assert!(unconfigured_with_steam_installed.is_unconfigured_display(true));
    assert!(
        !unconfigured_with_steam_installed.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr)
    );
    assert!(
        !unconfigured_with_steam_installed.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr)
    );
    assert_eq!(
        i18n::format_openxr_summary(UiLocale::ZhCn, true, &unconfigured_with_steam_installed),
        "当前默认选项：未设置 · 支持一键回滚：是"
    );
    assert_eq!(
        unconfigured_with_steam_installed.mismatch_repair_target(true),
        None,
        "unconfigured preferred_runtime=None with missing/3rd-party active_runtime.json must not report false mismatch"
    );

    // 后台离线时不将默认快照误判为「未设置」，双语标签直观标明外部 SteamVR（停用 PICO XR）
    assert!(!unconfigured_no_steam.is_unconfigured_display(false));
    assert_eq!(
        i18n::format_openxr_dropdown_trigger_label(UiLocale::ZhCn, false, &unconfigured_no_steam),
        "外部 SteamVR（停用 PICO XR）"
    );
    assert_eq!(
        i18n::format_openxr_dropdown_trigger_label(UiLocale::En, false, &unconfigured_no_steam),
        "External SteamVR (Disable PICO XR)"
    );

    // 激活 PICO XR 或磁盘真实指向有效 SteamVR 时正常展示对应勾选与标签
    let active_pico_no_steam = oxr_view(true, false, Some(OpenXrRuntimeChoice::OpenXr), false);
    let active_steamvr = oxr_view(false, true, None, true);
    assert!(active_pico_no_steam.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr));
    assert!(active_steamvr.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert_eq!(
        i18n::format_openxr_summary(UiLocale::ZhCn, true, &active_pico_no_steam),
        "当前默认选项：PICO XR · 支持一键回滚：否"
    );
    assert_eq!(
        i18n::format_openxr_summary(UiLocale::ZhCn, true, &active_steamvr),
        "当前默认选项：外部 SteamVR（停用 PICO XR） · 支持一键回滚：是"
    );
    assert_eq!(
        i18n::format_openxr_summary(UiLocale::En, true, &active_steamvr),
        "Current default: External SteamVR (Disable PICO XR) · Rollback available: Yes"
    );

    // 1c) xrizer 诊断只读文案覆盖：离线 / 未检测到 / 已接管 / 已检测但未接管，且英文零 CJK
    let xrizer_absent = oxr_view(true, false, Some(OpenXrRuntimeChoice::OpenXr), false);
    let xrizer_active = OpenXrRuntimeActivationView {
        xrizer_detected_path: Some("/opt/xrizer".to_owned()),
        is_xrizer_active: true,
        openvr_active_runtime_path: Some("/opt/xrizer".to_owned()),
        ..xrizer_absent.clone()
    };
    let xrizer_detected_inactive = OpenXrRuntimeActivationView {
        xrizer_detected_path: Some("/opt/xrizer".to_owned()),
        is_xrizer_active: false,
        openvr_active_runtime_path: Some(
            "/home/u/.local/share/Steam/steamapps/common/SteamVR".to_owned(),
        ),
        ..xrizer_absent.clone()
    };
    let xrizer_uninstalled_pending_restore = OpenXrRuntimeActivationView {
        is_pico_active: false,
        is_steamvr_active: true,
        preferred_runtime: Some(OpenXrRuntimeChoice::SteamXr),
        can_rollback: true,
        xrizer_detected_path: None,
        is_xrizer_active: false,
        has_pending_openvr_restore: true,
        ..OpenXrRuntimeActivationView::default()
    };
    for (online_flag, sample) in [
        (false, &xrizer_absent),
        (true, &xrizer_absent),
        (true, &xrizer_active),
        (true, &xrizer_detected_inactive),
        (true, &xrizer_uninstalled_pending_restore),
    ] {
        let zh = i18n::format_xrizer_compat_status(UiLocale::ZhCn, online_flag, sample);
        let en = i18n::format_xrizer_compat_status(UiLocale::En, online_flag, sample);
        assert!(!zh.trim().is_empty());
        assert!(!en.trim().is_empty());
        assert!(
            !pico_ipc::control::contains_cjk(&en),
            "English xrizer diagnostic status must contain zero CJK: {en}"
        );
    }
    assert!(
        i18n::format_xrizer_compat_status(
            UiLocale::ZhCn,
            true,
            &xrizer_uninstalled_pending_restore
        )
        .contains("尚未还原")
    );
    let zh_pending_mismatch =
        i18n::format_openxr_mismatch_notice(UiLocale::ZhCn, &xrizer_uninstalled_pending_restore);
    let en_pending_mismatch =
        i18n::format_openxr_mismatch_notice(UiLocale::En, &xrizer_uninstalled_pending_restore);
    assert!(zh_pending_mismatch.contains("尚未还原"));
    assert!(!pico_ipc::control::contains_cjk(&en_pending_mismatch));
    assert!(
        i18n::format_xrizer_compat_status(UiLocale::ZhCn, true, &xrizer_absent)
            .contains("未检测到")
    );
    assert!(
        i18n::format_xrizer_compat_status(UiLocale::ZhCn, true, &xrizer_active)
            .contains("已自动接管（/opt/xrizer）")
    );

    // 2) 系统与诊断 OpenXR 卡片：一致、未配置或离线时纯只读（None），仅在磁盘实际指向与已落盘配置不一致时暴露重写修复目标
    for (online, view) in [
        (
            false,
            oxr_view(false, false, Some(OpenXrRuntimeChoice::OpenXr), false),
        ),
        (
            false,
            oxr_view(true, false, Some(OpenXrRuntimeChoice::SteamXr), true),
        ),
        (
            true,
            oxr_view(true, false, Some(OpenXrRuntimeChoice::OpenXr), false),
        ),
        (true, oxr_view(true, false, None, true)),
        (true, oxr_view(false, false, None, false)),
        (true, oxr_view(false, false, None, true)),
        (true, oxr_view(false, true, None, true)),
        (
            true,
            oxr_view(false, true, Some(OpenXrRuntimeChoice::SteamXr), true),
        ),
        (
            true,
            oxr_view(false, false, Some(OpenXrRuntimeChoice::SteamXr), false),
        ),
    ] {
        assert_eq!(
            view.mismatch_repair_target(online),
            None,
            "consistent/unconfigured/offline state ({online}, {view:?}) must stay strictly read-only"
        );
    }

    // 已配置 PICO XR 但磁盘缺失/非 PICO -> 重写修复为 OpenXr
    assert_eq!(
        oxr_view(false, false, Some(OpenXrRuntimeChoice::OpenXr), false)
            .mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::OpenXr)
    );
    // 已显式落盘配置 SteamVR 且本机有 SteamVR（can_rollback == true），但磁盘被外部删除或改为第三方（如 Monado）-> 重写修复为 SteamXr
    let configured_steam_missing_disk =
        oxr_view(false, false, Some(OpenXrRuntimeChoice::SteamXr), true);
    assert!(!configured_steam_missing_disk.is_unconfigured_display(true));
    assert_eq!(
        configured_steam_missing_disk.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    // 配置 SteamVR 但磁盘指向 PICO（有 SteamVR vs 无 SteamVR）
    assert_eq!(
        oxr_view(true, false, Some(OpenXrRuntimeChoice::SteamXr), true)
            .mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    assert_eq!(
        oxr_view(true, false, Some(OpenXrRuntimeChoice::SteamXr), false)
            .mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::OpenXr)
    );

    for view in [
        oxr_view(false, false, Some(OpenXrRuntimeChoice::OpenXr), false),
        configured_steam_missing_disk,
        oxr_view(true, false, Some(OpenXrRuntimeChoice::SteamXr), true),
        oxr_view(true, false, Some(OpenXrRuntimeChoice::SteamXr), false),
    ] {
        let zh_notice = i18n::format_openxr_mismatch_notice(UiLocale::ZhCn, &view);
        let en_notice = i18n::format_openxr_mismatch_notice(UiLocale::En, &view);
        assert!(!zh_notice.trim().is_empty());
        assert!(!en_notice.trim().is_empty());
        assert!(
            !pico_ipc::control::contains_cjk(&en_notice),
            "English OpenXR mismatch notice must contain zero CJK: {en_notice}"
        );
    }

    // 3) UI 源码护栏：系统与诊断页已移除常驻重复切换按钮，仅保留只读诊断与异常失步重写修复入口
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let diag_src = fs::read_to_string(manifest_dir.join("src/ui/system_diag_view.rs")).unwrap();
    for removed in [
        "btn-sys-switch-oxr",
        "switch_system_openxr_runtime",
        "BtnActivatePicoOpenXr",
        "BtnRollbackOpenXr",
        "BtnSwitchSteamVr",
        "runtime_switch_feedback",
    ] {
        assert!(
            !diag_src.contains(removed),
            "system_diag_view.rs must not contain removed duplicate switch control {removed}"
        );
    }
    for required in [
        "alert-sys-oxr-err",
        "alert-sys-oxr-mismatch",
        "btn-sys-repair-oxr",
        "oxr.mismatch_repair_target(",
        "format_xrizer_compat_status(",
    ] {
        assert!(
            diag_src.contains(required),
            "system_diag_view.rs must retain read-only diagnostic / mismatch repair hook {required}"
        );
    }
    let settings_src = read_module_sources(
        manifest_dir,
        "src/ui/settings_view.rs",
        "src/ui/settings_view",
    );
    assert!(settings_src.contains("oxr.is_choice_selected("));
    assert!(settings_src.contains("format_openxr_dropdown_trigger_label("));
    assert!(settings_src.contains("runtime_choice_label(locale, choice)"));
}

#[test]
fn settings_per_field_sync_merge_and_unique_dropdown_scroll_ids() {
    use pico_ipc::control::COLOR_MODE_NONE_LINKED_UI_GAMMA;
    use std::path::Path;

    // 1) 单字段防抖期间：仅保留正在防抖的字段，其余串流字段与连接策略实时合入后台快照
    let mut form = SettingsFormState::from_daemon_state(&DaemonStateView::default());
    form.set_desktop_sharpen_pct(80).unwrap();
    let seq = form.schedule_debounced_streaming();

    let mut remote = DaemonStateView::default();
    remote.streaming_settings.desktop_sharpen_pct = 10;
    remote.streaming_settings.audio_output = AudioOutputMode::Hmd;
    remote.connect_policy.auto_km_reverse_control = true;
    form.sync_from_daemon(&remote);

    assert_eq!(form.draft_streaming.desktop_sharpen_pct, 80);
    assert_eq!(form.draft_streaming.audio_output, AudioOutputMode::Hmd);
    assert!(form.draft_policy.auto_km_reverse_control);

    let cmd = form
        .consume_debounced_streaming(seq)
        .unwrap()
        .expect("防抖到期应发出合并后的配置");
    match cmd {
        ControlCommand::UpdateStreamingSettings(ref s) => {
            assert_eq!(s.desktop_sharpen_pct, 80);
            assert_eq!(s.audio_output, AudioOutputMode::Hmd);
        }
        other => panic!("unexpected command: {other:?}"),
    }
    let w_sharpen = form.begin_tracked_write();
    form.finish_tracked_streaming_write_ok(w_sharpen, form.draft_streaming.clone());

    // 2) 多请求并发在途 + 防抖：单请求失败回滚仅还原其自身负责且无后续覆盖的字段
    form.apply_streaming_immediate(|s| s.game_asw = true)
        .unwrap();
    let w_asw = form.begin_tracked_write();

    form.apply_policy_immediate(|p| p.confirm_wireless_connect = false)
        .unwrap();
    let w_policy = form.begin_tracked_write();

    form.set_game_sharpen_pct(62).unwrap();
    let _seq2 = form.schedule_debounced_streaming();

    let mut remote2 = remote.clone();
    remote2.streaming_settings.desktop_sharpen_pct = 80;
    remote2.streaming_settings.game_asw = false;
    remote2.streaming_settings.game_sharpen_pct = 75;
    remote2.streaming_settings.game_hand_tracking = true;
    remote2.connect_policy.confirm_wireless_connect = true;
    form.sync_from_daemon(&remote2);

    assert!(form.draft_streaming.game_asw);
    assert_eq!(form.draft_streaming.game_sharpen_pct, 62);
    assert!(form.draft_streaming.game_hand_tracking);
    assert!(!form.draft_policy.confirm_wireless_connect);

    form.finish_tracked_write_err(w_asw, "timeout", true);
    assert!(!form.draft_streaming.game_asw);
    assert_eq!(form.draft_streaming.game_sharpen_pct, 62);
    assert!(!form.draft_policy.confirm_wireless_connect);

    form.finish_tracked_policy_write_ok(w_policy, form.draft_policy.clone());

    // 3) ColorMode::None 联动伽马 1.11 在途期间不被旧快照冲回旧值
    form.apply_streaming_immediate(|s| {
        s.game_color_mode = ColorMode::None;
        s.game_gamma_ui = COLOR_MODE_NONE_LINKED_UI_GAMMA;
    })
    .unwrap();
    let w_color = form.begin_tracked_write();
    form.sync_from_daemon(&remote2);
    assert_eq!(form.draft_streaming.game_color_mode, ColorMode::None);
    assert!((form.draft_streaming.game_gamma_ui - COLOR_MODE_NONE_LINKED_UI_GAMMA).abs() < 1e-9);
    form.finish_tracked_streaming_write_ok(w_color, form.draft_streaming.clone());

    // 4) 下拉 Popover 滚动容器 ID 唯一，不再重复复用 popover-game-res-scroll
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let settings_src = read_module_sources(
        manifest_dir,
        "src/ui/settings_view.rs",
        "src/ui/settings_view",
    );
    assert_eq!(
        settings_src.matches("\"popover-game-res-scroll\"").count(),
        1
    );
    assert_eq!(
        settings_src
            .matches("\"popover-game-face-tracking-scroll\"")
            .count(),
        1
    );

    // 5) 在途写尚未落地时改回原 committed 值（A -> B -> A）：第 2 次必须照常发出覆盖写并保持锁定，防止首笔快照把草稿冲回 B
    let mut aba = SettingsFormState::from_daemon_state(&DaemonStateView::default());
    assert!(!aba.committed_streaming.game_asw);
    assert!(aba.committed_policy.confirm_wireless_connect);
    assert_eq!(aba.committed_streaming.desktop_sharpen_pct, 0);

    // 5a) 串流立即开关 false -> true -> false
    assert!(
        aba.apply_streaming_immediate(|s| s.game_asw = true)
            .unwrap()
            .is_some()
    );
    let applied_b = aba.draft_streaming.clone();
    let w1 = aba.begin_tracked_write();
    let revert_cmd = aba
        .apply_streaming_immediate(|s| s.game_asw = false)
        .unwrap()
        .expect("首笔写仍在途时切回原 committed 值必须继续发出覆盖写命令");
    let applied_a = aba.draft_streaming.clone();
    let w2 = aba.begin_tracked_write();
    if let ControlCommand::UpdateStreamingSettings(s) = revert_cmd {
        assert!(!s.game_asw);
    } else {
        panic!("expected UpdateStreamingSettings");
    }

    // 首笔完成并收到后台 StateSnapshot(B)：因 w2 仍在途锁住 game_asw，草稿绝不被冲回 true
    aba.finish_tracked_streaming_write_ok(w1, applied_b.clone());
    assert!(
        !aba.committed_streaming.game_asw,
        "存在更新的在途 w2 时，w1 完成不应提前改写同字段 committed"
    );
    let mut snap_b = DaemonStateView::default();
    snap_b.streaming_settings.game_asw = true;
    aba.sync_from_daemon(&snap_b);
    assert!(!aba.draft_streaming.game_asw);

    aba.finish_tracked_streaming_write_ok(w2, applied_a);
    let snap_a = DaemonStateView::default();
    aba.sync_from_daemon(&snap_a);
    assert!(!aba.draft_streaming.game_asw);

    // 5b) 连接策略立即开关 true -> false -> true，以及完成回调乱序（w_pol2 先于 w_pol1 完成）
    assert!(
        aba.apply_policy_immediate(|p| p.confirm_wireless_connect = false)
            .is_some()
    );
    let pol_b = aba.draft_policy.clone();
    let w_pol1 = aba.begin_tracked_write();
    assert!(
        aba.apply_policy_immediate(|p| p.confirm_wireless_connect = true)
            .is_some(),
        "连接策略首笔写仍在途时切回原值不可被短路丢弃"
    );
    let pol_a = aba.draft_policy.clone();
    let w_pol2 = aba.begin_tracked_write();
    aba.finish_tracked_policy_write_ok(w_pol2, pol_a);
    assert!(aba.committed_policy.confirm_wireless_connect);
    aba.finish_tracked_policy_write_ok(w_pol1, pol_b);
    assert!(
        aba.committed_policy.confirm_wireless_connect,
        "晚到的旧 write_id 完成回调不得把 committed_policy 覆盖回旧值"
    );

    // 5c) 防抖滑块 0 -> 80（已在途）期间拖回 0 触发第 2 次防抖到期
    aba.set_desktop_sharpen_pct(80).unwrap();
    let d_seq1 = aba.schedule_debounced_streaming();
    assert!(aba.consume_debounced_streaming(d_seq1).unwrap().is_some());
    let sharpen_80 = aba.draft_streaming.clone();
    let w_sh1 = aba.begin_tracked_write();

    aba.set_desktop_sharpen_pct(0).unwrap();
    let d_seq2 = aba.schedule_debounced_streaming();
    let revert_slider_cmd = aba
        .consume_debounced_streaming(d_seq2)
        .unwrap()
        .expect("首笔滑块写仍在途时拖回原值 0 防抖到期必须继续下发");
    let sharpen_0 = aba.draft_streaming.clone();
    let w_sh2 = aba.begin_tracked_write();
    if let ControlCommand::UpdateStreamingSettings(s) = revert_slider_cmd {
        assert_eq!(s.desktop_sharpen_pct, 0);
    } else {
        panic!("expected UpdateStreamingSettings");
    }
    // 模拟 w_sh2 先成功、w_sh1 晚到报错：晚到的旧失败回调不得把已成功的 0 回滚掉
    aba.finish_tracked_streaming_write_ok(w_sh2, sharpen_0);
    aba.finish_tracked_write_err(w_sh1, "late error", true);
    let _ = sharpen_80;
    assert_eq!(aba.draft_streaming.desktop_sharpen_pct, 0);

    // 6) 离线瞬间写入 debounced_mask 但未发起 schedule_debounced_streaming 时，重连 sync_from_daemon 必须清空残留位
    let mut offline_form = SettingsFormState::from_daemon_state(&DaemonStateView::default());
    offline_form.set_desktop_sharpen_pct(77).unwrap();
    assert!(offline_form.pending_debounce_seq.is_none());
    offline_form.sync_from_daemon(&DaemonStateView::default());
    assert_eq!(offline_form.draft_streaming.desktop_sharpen_pct, 0);
    // 随后编辑另一字段防抖期间，后台推送 desktop_sharpen_pct = 65 不得被之前离线残留位误锁
    offline_form.set_game_sharpen_pct(40).unwrap();
    let _seq_online = offline_form.schedule_debounced_streaming();
    let mut remote_after_reconnect = DaemonStateView::default();
    remote_after_reconnect
        .streaming_settings
        .desktop_sharpen_pct = 65;
    offline_form.sync_from_daemon(&remote_after_reconnect);
    assert_eq!(
        offline_form.draft_streaming.desktop_sharpen_pct, 65,
        "重连同步后不应残留旧防抖锁定位"
    );
    assert_eq!(offline_form.draft_streaming.game_sharpen_pct, 40);

    // 7) UI 下发入口守护：立即提交与防抖到期消费前必须调用 reconcile_settings_with_latest_ipc 预合并最新后台快照
    let mod_src = read_ui_mod_sources(manifest_dir);
    for needle in [
        "self.reconcile_settings_with_latest_ipc();\n        match self.settings.apply_streaming_immediate",
        "self.reconcile_settings_with_latest_ipc();\n        if let Some(cmd) = self.settings.apply_policy_immediate",
        "view.reconcile_settings_with_latest_ipc();\n                match view.settings.consume_debounced_streaming",
    ] {
        assert!(
            mod_src.contains(needle),
            "ui/mod.rs must pre-reconcile ipc.latest_state() before building outbound command: missing `{needle}`"
        );
    }
}
