use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use pico_agent::abr::{
    AbrConfig, AbrController, AbrReason, AbrSignalSample, DEFAULT_DESKTOP_ABR_FLOOR_KBPS,
    DEFAULT_VR_ABR_FLOOR_KBPS,
};
use pico_agent::audio::{
    AUDIO_PCM_10MS_BYTES, AudioBridge, DownlinkCaptureMode, HmdMetadataAction, HmdRoutePhase,
    HmdRouteTracker, PCM_FRAME_BYTES_10MS, PIPEWIRE_VIRTUAL_SINK_NODE_NAME, QuitFlushDecision,
    RestoreFlushTracker, fill_pcm_from_ring_nonblocking,
};
use pico_agent::media_gate::MediaSessionGate;
use pico_agent::udp_probe::UdpProbeLossWindow;
use pico_agent::video_encoder::compute_constant_qp_for_bitrate;

use pico_ipc::control::AudioOutputMode;

use super::harness::*;

// =============================================================================
// 2. ABR 控制器与滑动丢包窗口纯逻辑单测
// =============================================================================

#[test]
fn udp_probe_loss_window_recovers_after_early_burst_loss() {
    let mut win = UdpProbeLossWindow::new(8);
    win.reset(0);

    // 早期丢掉 seq=2,3,4（仅收到 seq=1,5 -> 累计 3/5=60% 丢包；窗口 seq 1..5 内 3/4=75% 丢包）
    let (cum1, w1) = win.record(1, 1);
    assert_eq!(cum1, 0.0);
    assert_eq!(w1, 0.0);
    let (cum2, w2) = win.record(5, 2);
    assert!((cum2 - 0.6).abs() < 1e-5);
    assert!((w2 - 0.75).abs() < 1e-5);

    // 后续连续 10 个探针 0 丢包：累计丢包仍 > 0，但滑动窗口丢包率平滑回落至 0.0
    let mut rx = 2u32;
    let mut last_cum = 0.0;
    let mut last_win = 1.0;
    for seq in 6..=15 {
        rx += 1;
        let (c, w) = win.record(seq, rx);
        last_cum = c;
        last_win = w;
    }
    assert!(last_cum > 0.15, "cumulative loss should remain > 0");
    assert!(
        last_win.abs() < 1e-6,
        "window loss should recover to 0.0, got {last_win}"
    );
}

#[test]
fn abr_controller_reacts_to_loss_rtt_backpressure_cooldown_floor_recovery_and_toggle() {
    // 1) 丢包触发降码率 + 冷却防抖 + 最低码率下限保护
    let mut abr = AbrController::new(true, 60_000, AbrConfig::for_vr());
    assert!(!abr.is_active());
    assert_eq!(abr.target_kbps(), 60_000);
    assert_eq!(abr.floor_kbps(), 12_000); // max(8_000, 60_000 * 0.20)

    // 建立基线 RTT = 4 ms
    let base = abr.evaluate(AbrSignalSample {
        now_ms: 1_000,
        rtt_us: Some(4_000),
        window_loss_ratio: 0.0,
        queue_depth: 0,
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 0,
    });
    assert!(!base.active);
    assert!(!base.changed);
    assert_eq!(base.baseline_rtt_us, Some(4_000));

    // 轻度丢包 2% -> 平滑下降 15%（60_000 -> 51_000）
    let d1 = abr.evaluate(AbrSignalSample {
        now_ms: 2_000,
        rtt_us: Some(5_000),
        window_loss_ratio: 0.02,
        queue_depth: 0,
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 0,
    });
    assert!(d1.active);
    assert!(d1.changed);
    assert_eq!(d1.reason, AbrReason::DecreasedLoss);
    assert_eq!(d1.target_bitrate_kbps, 51_000);

    // 冷却窗口内（+300 ms < 1,000 ms）再次严重丢包不得连续锯齿下跌
    let cooldown = abr.evaluate(AbrSignalSample {
        now_ms: 2_300,
        rtt_us: Some(5_000),
        window_loss_ratio: 0.10,
        queue_depth: 0,
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 0,
    });
    assert_eq!(cooldown.reason, AbrReason::CooldownHold);
    assert!(!cooldown.changed);
    assert_eq!(cooldown.target_bitrate_kbps, 51_000);

    // 冷却结束后持续重度拥塞，最低钳制在 floor_kbps = 12_000，不跌穿
    let mut t = 3_500u64;
    for _ in 0..10 {
        let _ = abr.evaluate(AbrSignalSample {
            now_ms: t,
            rtt_us: Some(60_000),
            window_loss_ratio: 0.12,
            queue_depth: 400,
            queue_capacity: 512,
            queue_dropped_delta: 2,
            queue_wait_ms: 40,
        });
        t += 1_200;
    }
    assert_eq!(abr.target_kbps(), 12_000);
    assert!(abr.is_active());

    // 2) 链路恢复稳定：观察期内保持，观察期满后渐进探测回升直至用户上限（60_000）
    let hold = abr.evaluate(AbrSignalSample {
        now_ms: t,
        rtt_us: Some(4_000),
        window_loss_ratio: 0.0,
        queue_depth: 0,
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 0,
    });
    assert_eq!(hold.reason, AbrReason::HoldingClean);
    assert_eq!(hold.target_bitrate_kbps, 12_000);

    let mut recovered_steps = 0u32;
    let mut now = t + 1_000;
    while abr.target_kbps() < 60_000 && now < t + 60_000 {
        let prev = abr.target_kbps();
        let d = abr.evaluate(AbrSignalSample {
            now_ms: now,
            rtt_us: Some(4_000),
            window_loss_ratio: 0.0,
            queue_depth: 0,
            queue_capacity: 512,
            queue_dropped_delta: 0,
            queue_wait_ms: 0,
        });
        if d.changed {
            assert_eq!(d.reason, AbrReason::Recovering);
            assert!(d.target_bitrate_kbps > prev);
            recovered_steps += 1;
        }
        now += 1_000;
    }
    assert!(recovered_steps >= 5, "recovery should step gradually");
    assert_eq!(abr.target_kbps(), 60_000);
    assert!(!abr.is_active());

    // 3) 单独 RTT 飙升触发降码率
    let rtt_drop = abr.evaluate(AbrSignalSample {
        now_ms: now + 2_000,
        rtt_us: Some(50_000), // +46 ms > 40 ms severe
        window_loss_ratio: 0.0,
        queue_depth: 0,
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 0,
    });
    assert_eq!(rtt_drop.reason, AbrReason::DecreasedRtt);
    assert!(rtt_drop.target_bitrate_kbps < 60_000);
    assert!(rtt_drop.active);

    // 4) 单独发送队列背压触发降码率
    let bp_drop = abr.evaluate(AbrSignalSample {
        now_ms: now + 4_000,
        rtt_us: Some(4_000),
        window_loss_ratio: 0.0,
        queue_depth: 220, // 43% > 35% mild
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 15,
    });
    assert_eq!(bp_drop.reason, AbrReason::DecreasedBackpressure);
    assert!(bp_drop.target_bitrate_kbps < rtt_drop.target_bitrate_kbps);

    // 5) 组合信号（轻度丢包 + 轻度队列背压）升级为组合降码率
    let combo = abr.evaluate(AbrSignalSample {
        now_ms: now + 6_000,
        rtt_us: Some(4_000),
        window_loss_ratio: 0.02,
        queue_depth: 200,
        queue_capacity: 512,
        queue_dropped_delta: 0,
        queue_wait_ms: 12,
    });
    assert_eq!(combo.reason, AbrReason::DecreasedCombined);
    assert!(combo.target_bitrate_kbps < bp_drop.target_bitrate_kbps);

    // 6) 中途下调码率上限立即钳制；关闭「自动码率」立即恢复到上限并置 active = false
    let clamped = abr.set_ceiling_kbps(20_000);
    assert_eq!(clamped.ceiling_bitrate_kbps, 20_000);
    assert!(clamped.target_bitrate_kbps <= 20_000);

    let disabled = abr.set_enabled(false);
    assert!(!disabled.active);
    assert_eq!(disabled.reason, AbrReason::Disabled);
    assert_eq!(disabled.target_bitrate_kbps, 20_000);

    // 关闭状态下即使发生重度拥塞也不降码率
    let ignored = abr.evaluate(AbrSignalSample {
        now_ms: now + 8_000,
        rtt_us: Some(120_000),
        window_loss_ratio: 0.25,
        queue_depth: 500,
        queue_capacity: 512,
        queue_dropped_delta: 10,
        queue_wait_ms: 50,
    });
    assert!(!ignored.active);
    assert!(!ignored.changed);
    assert_eq!(ignored.target_bitrate_kbps, 20_000);

    // Desktop 配置下限检查
    let desktop_abr = AbrController::new(true, 10_000, AbrConfig::for_desktop());
    assert_eq!(desktop_abr.floor_kbps(), DEFAULT_DESKTOP_ABR_FLOOR_KBPS);
    let vr_low_abr = AbrController::new(true, 20_000, AbrConfig::for_vr());
    assert_eq!(vr_low_abr.floor_kbps(), DEFAULT_VR_ABR_FLOOR_KBPS);
}

// =============================================================================
// 4. Reviewer R1 专项回归测试（P1-1 ~ P1-4, P2-2）
// =============================================================================

#[test]
fn hmd_routing_state_machine_handles_delayed_bind_fast_restore_external_override_and_quit_sync() {
    let speaker_json = r#"{"name":"alsa_output.pci-speaker"}"#;
    let headphone_json = r#"{"name":"bluez_output.headphones"}"#;
    let virtual_sink_json = format!(r#"{{"name":"{PIPEWIRE_VIRTUAL_SINK_NODE_NAME}"}}"#);

    // 场景 A：default metadata 延迟绑定 — 虚拟 Sink 预热定时器先到期时不能静默放弃，
    // 须保留 PendingBind，待 metadata 绑定并完成初始 core.sync 后立即补切。
    let mut tracker = HmdRouteTracker::new();
    tracker.on_enter_hmd_mode();
    assert_eq!(tracker.phase(), &HmdRoutePhase::PendingBind);
    assert_eq!(tracker.on_virtual_sink_ready(true), HmdMetadataAction::None);
    assert_eq!(tracker.phase(), &HmdRoutePhase::PendingBind);

    tracker.on_metadata_bound();
    assert!(tracker.is_metadata_bound());
    assert!(!tracker.is_initial_sink_synced());
    tracker.on_default_sink_property(Some(speaker_json));
    assert_eq!(tracker.phase(), &HmdRoutePhase::PendingBind);

    let apply_action = tracker.on_metadata_initial_sync_done(true);
    assert_eq!(
        apply_action,
        HmdMetadataAction::SetVirtualSink(virtual_sink_json.clone())
    );
    assert_eq!(
        tracker.phase(),
        &HmdRoutePhase::Requested {
            saved_sink: Some(speaker_json.to_owned())
        }
    );

    // 场景 B：在服务端确认 pico-headset-audio 之前收到延迟到达的旧 default.audio.sink 回推，
    // 绝不能误判为用户手动改回（不得切为 ExternallyOverridden，也不得破坏 saved_sink）。
    tracker.on_default_sink_property(Some(speaker_json));
    assert_eq!(
        tracker.phase(),
        &HmdRoutePhase::Requested {
            saved_sink: Some(speaker_json.to_owned())
        }
    );

    // 场景 C：处于 Requested（尚未收到服务端确认）时快速切模式或断连，restore_if_routed 必须恢复 saved_sink。
    assert_eq!(
        tracker.restore_if_routed(),
        HmdMetadataAction::RestoreSink(Some(speaker_json.to_owned()))
    );
    assert_eq!(tracker.phase(), &HmdRoutePhase::Idle);

    // 场景 D：进入 Confirmed 之后用户主动切到外部新设备，转入 ExternallyOverridden 且退出时不覆盖用户新选择。
    tracker.on_enter_hmd_mode();
    assert_eq!(
        tracker.on_virtual_sink_ready(true),
        HmdMetadataAction::SetVirtualSink(virtual_sink_json.clone())
    );
    tracker.on_default_sink_property(Some(&virtual_sink_json));
    assert_eq!(
        tracker.phase(),
        &HmdRoutePhase::Confirmed {
            saved_sink: Some(speaker_json.to_owned())
        }
    );
    tracker.on_default_sink_property(Some(headphone_json));
    assert_eq!(tracker.phase(), &HmdRoutePhase::ExternallyOverridden);
    assert_eq!(tracker.restore_if_routed(), HmdMetadataAction::None);
    assert_eq!(tracker.last_external_default_sink(), Some(headphone_json));

    // 下次重新进入 Hmd 模式时应捕获用户新选的 headphone_json 作为 saved_sink。
    tracker.on_enter_hmd_mode();
    assert_eq!(
        tracker.on_virtual_sink_ready(true),
        HmdMetadataAction::SetVirtualSink(virtual_sink_json)
    );
    assert_eq!(
        tracker.phase(),
        &HmdRoutePhase::Requested {
            saved_sink: Some(headphone_json.to_owned())
        }
    );
    assert_eq!(
        tracker.restore_if_routed(),
        HmdMetadataAction::RestoreSink(Some(headphone_json.to_owned()))
    );

    // 场景 E：Quit 退出刷写同步协调器（ConfigureDownlink(Disabled) 紧接 Quit、未确认超时兜底、无需恢复立退）。
    let mut flush = RestoreFlushTracker::new();
    assert_eq!(flush.on_quit_requested(), QuitFlushDecision::QuitNow);

    flush.on_restore_sync_started(42);
    assert!(flush.has_pending_restore_sync());
    assert_eq!(flush.on_quit_requested(), QuitFlushDecision::WaitForSync);
    assert!(flush.is_waiting_for_quit());
    // 非匹配 seq 不提前退出
    assert!(!flush.on_core_done(41));
    assert!(flush.is_waiting_for_quit());
    // 匹配 seq 到达后立刻触发 quit
    assert!(flush.on_core_done(42));
    assert!(!flush.has_pending_restore_sync());
    assert!(!flush.is_waiting_for_quit());

    // 若服务端无响应，超时兜底清理状态并强制退出
    flush.on_restore_sync_started(99);
    assert_eq!(flush.on_quit_requested(), QuitFlushDecision::WaitForSync);
    assert!(flush.on_quit_timeout());
    assert!(!flush.has_pending_restore_sync());
    assert!(!flush.is_waiting_for_quit());
}

#[test]
fn audio_bridge_same_mode_renegotiation_updates_sender_without_recreating_downlink_stream() {
    let gate = Arc::new(MediaSessionGate::new());
    let _grant = gate.grant();
    let rec = RecordingAudioBackend::default();
    let state = Arc::clone(&rec.state);
    let mut bridge = AudioBridge::new(Box::new(rec), Arc::clone(&gate));
    bridge.update_policy(AudioOutputMode::Hmd, true);

    let (tx1, mut rx1) = tokio::sync::mpsc::channel(4);
    bridge.set_streaming_active(true, Some(tx1));
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.downlink_modes,
            vec![DownlinkCaptureMode::IsolatedVirtualSink]
        );
        st.active_downlink_tx
            .as_ref()
            .unwrap()
            .try_send([0x11u8; PCM_FRAME_BYTES_10MS])
            .unwrap();
    }
    assert_eq!(rx1.try_recv().unwrap(), [0x11u8; PCM_FRAME_BYTES_10MS]);

    // 活跃桌面串流切分辨率或增删虚拟屏再次调用 set_streaming_active(true, new_tx)：
    // 不得触发同模式流重建，原地切换到新 tx 且新 tx 正常收包。
    let (tx2, mut rx2) = tokio::sync::mpsc::channel(4);
    bridge.set_streaming_active(true, Some(tx2));
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.downlink_modes,
            vec![DownlinkCaptureMode::IsolatedVirtualSink],
            "same-mode renegotiation must not recreate PipeWire downlink stream"
        );
        st.active_downlink_tx
            .as_ref()
            .unwrap()
            .try_send([0x22u8; PCM_FRAME_BYTES_10MS])
            .unwrap();
    }
    assert_eq!(rx2.try_recv().unwrap(), [0x22u8; PCM_FRAME_BYTES_10MS]);
    assert!(rx1.try_recv().is_err());
}

#[test]
fn legacy_playback_ring_nonblocking_handles_data_underflow_unauthorized_and_lock_contention() {
    let ring = Arc::new(Mutex::new(VecDeque::<u8>::new()));
    let half_pcm = make_tone_pcm(AUDIO_PCM_10MS_BYTES / 2, 1234);
    ring.lock().unwrap().extend(&half_pcm);

    // 1) 未授权：填零输出静音且不消费环形缓冲数据
    let mut dst = vec![0xAAu8; AUDIO_PCM_10MS_BYTES];
    assert_eq!(fill_pcm_from_ring_nonblocking(&mut dst, false, &ring), 0);
    assert!(dst.iter().all(|&b| b == 0));
    assert_eq!(ring.lock().unwrap().len(), AUDIO_PCM_10MS_BYTES / 2);

    // 2) 互斥锁竞争（模拟主循环持锁写入时 RT_PROCESS 回调尝试 try_lock）：不阻塞且填零输出静音
    {
        let _held_lock = ring.lock().unwrap();
        let mut contended_dst = vec![0x55u8; AUDIO_PCM_10MS_BYTES];
        assert_eq!(
            fill_pcm_from_ring_nonblocking(&mut contended_dst, true, &ring),
            0
        );
        assert!(contended_dst.iter().all(|&b| b == 0));
    }

    // 3) 授权且半帧欠载：前半段拷贝真实 PCM，后半段欠载补零静音
    let mut partial_dst = vec![0xFFu8; AUDIO_PCM_10MS_BYTES];
    let copied = fill_pcm_from_ring_nonblocking(&mut partial_dst, true, &ring);
    assert_eq!(copied, AUDIO_PCM_10MS_BYTES / 2);
    assert_eq!(&partial_dst[..copied], half_pcm.as_slice());
    assert!(partial_dst[copied..].iter().all(|&b| b == 0));
    assert!(ring.lock().unwrap().is_empty());
}

#[test]
fn constant_qp_bitrate_fallback_respects_extreme_driver_qp_bounds_without_panic() {
    // 常规驱动 [0, 51]：码率减半约 +6 QP，码率翻倍约 -6 QP，且限制在 [16, 46]
    assert_eq!(
        compute_constant_qp_for_bitrate(26, 40_000_000, 20_000_000, 0, 51),
        32
    );
    assert_eq!(
        compute_constant_qp_for_bitrate(26, 40_000_000, 80_000_000, 0, 51),
        20
    );
    assert_eq!(
        compute_constant_qp_for_bitrate(26, 40_000_000, 500_000, 0, 51),
        46
    );
    assert_eq!(
        compute_constant_qp_for_bitrate(26, 40_000_000, 400_000_000, 0, 51),
        16
    );

    // 极端驱动 max_qp < 16：绝不 panic，且结果严格位于 [min_qp, max_qp]
    let qp_low_max = compute_constant_qp_for_bitrate(10, 40_000_000, 10_000_000, 0, 12);
    assert!((0..=12).contains(&qp_low_max));
    assert_eq!(qp_low_max, 12);

    let qp_low_max_high_br = compute_constant_qp_for_bitrate(8, 20_000_000, 80_000_000, 4, 10);
    assert!((4..=10).contains(&qp_low_max_high_br));
    assert_eq!(qp_low_max_high_br, 10);

    // 极端驱动 min_qp > 46：绝不 panic，且结果严格位于 [min_qp, max_qp]
    let qp_high_min = compute_constant_qp_for_bitrate(48, 40_000_000, 10_000_000, 48, 51);
    assert!((48..=51).contains(&qp_high_min));
    assert_eq!(qp_high_min, 48);

    // 窄范围驱动 [20, 25] 与异常倒置上下界 (40, 10) 均安全收敛不 panic
    let qp_narrow = compute_constant_qp_for_bitrate(22, 40_000_000, 5_000_000, 20, 25);
    assert!((20..=25).contains(&qp_narrow));
    let qp_inverted = compute_constant_qp_for_bitrate(26, 40_000_000, 20_000_000, 40, 10);
    assert!((10..=40).contains(&qp_inverted));
}
