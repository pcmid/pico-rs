use std::sync::Arc;

use pico_agent::audio::{
    AUDIO_PCM_10MS_BYTES, AudioBridge, AudioGateDecision, DownlinkAudioPipeline,
    DownlinkCaptureMode, PcmFrameChunker, SilenceGate, SilenceGateDecision,
    build_pipewire_48khz_s16le_pod,
};
use pico_agent::media_gate::MediaSessionGate;

use pico_ipc::control::AudioOutputMode;

use super::harness::*;

// =============================================================================
// 1. 双向音频纯逻辑单测：任意分块 1,920 B 切帧、增益防溢出、静音门控、三模式切换与缓冲清零
// =============================================================================

#[test]
fn pcm_frame_chunker_splits_arbitrary_chunks_into_exact_1920b_frames() {
    let mut chunker = PcmFrameChunker::new();
    let total_bytes = AUDIO_PCM_10MS_BYTES * 5 + 333;
    let source: Vec<u8> = (0..total_bytes).map(|i| (i % 251) as u8).collect();

    // 模拟非对齐/多变 PipeWire quantum 输入（1 B、100 B、512 B、1,024 B、3,000 B、2,048 B）
    let step_sizes = [1usize, 100, 512, 1024, 3000, 2048, 777];
    let mut offset = 0usize;
    let mut step_idx = 0usize;
    let mut emitted = Vec::new();
    while offset < source.len() {
        let len = step_sizes[step_idx % step_sizes.len()].min(source.len() - offset);
        step_idx += 1;
        let frames = chunker.push_and_extract_frames(&source[offset..offset + len]);
        for frame in frames {
            assert_eq!(frame.len(), AUDIO_PCM_10MS_BYTES);
            emitted.push(frame);
        }
        offset += len;
    }

    assert_eq!(emitted.len(), 5);
    assert_eq!(chunker.buffered_len(), 333);
    let reconstructed: Vec<u8> = emitted.into_iter().flatten().collect();
    assert_eq!(reconstructed, &source[..AUDIO_PCM_10MS_BYTES * 5]);

    // 补足尾帧后精确产出第 6 帧且剩余 0 字节
    let pad = vec![0x5Au8; AUDIO_PCM_10MS_BYTES - 333];
    let last = chunker.push_and_extract_frames(&pad);
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].len(), AUDIO_PCM_10MS_BYTES);
    assert_eq!(chunker.buffered_len(), 0);
}

#[test]
fn headset_mic_pcm_passes_through_bit_exact_without_pc_software_gain_and_mutes_at_zero() {
    // M5：官方 Windows 端只在头显侧做硬件麦克风增益（通过 Ch1 audio.micVolume 下发），
    // PC 侧不做任何软件倍增/饱和削波，仅 0% 时兜底全零静音。
    let gate = Arc::new(MediaSessionGate::new());
    let grant = gate.grant();
    let session_gen = grant.generation();
    let rec = RecordingAudioBackend::default();
    let state = Arc::clone(&rec.state);
    let mut bridge = AudioBridge::new(Box::new(rec), Arc::clone(&gate));
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    bridge.set_streaming_active(true, Some(tx));

    let input_samples: [i16; 8] = [0, 1000, -1000, 16_384, -16_384, 25_000, i16::MAX, i16::MIN];
    let mut raw = Vec::with_capacity(AUDIO_PCM_10MS_BYTES);
    while raw.len() < AUDIO_PCM_10MS_BYTES {
        for s in input_samples {
            if raw.len() + 2 <= AUDIO_PCM_10MS_BYTES {
                raw.extend_from_slice(&s.to_le_bytes());
            }
        }
    }

    // 25% / 50% / 100% / 越界 200%：全部位级无损透传，绝不做 0.5x 或 2.0x 软件缩放削波
    for pct in [25u8, 50u8, 100u8, 200u8] {
        state.lock().unwrap().virtual_mic_frames.clear();
        bridge.update_policy_with_volume(AudioOutputMode::Both, true, pct);
        let dec = bridge.ingest_headset_mic_pcm(session_gen, &raw).unwrap();
        assert_eq!(dec, AudioGateDecision::Allowed);
        let st = state.lock().unwrap();
        assert_eq!(st.virtual_mic_frames.len(), 1);
        assert_eq!(
            st.virtual_mic_frames[0], raw,
            "mic_volume_pct={pct} 时 PC 侧应位级无损透传头显麦克风 PCM，不做二次软件增益"
        );
    }

    // 0%：安全静音兜底，严格全零
    state.lock().unwrap().virtual_mic_frames.clear();
    bridge.update_policy_with_volume(AudioOutputMode::Both, true, 0);
    let dec = bridge.ingest_headset_mic_pcm(session_gen, &raw).unwrap();
    assert_eq!(dec, AudioGateDecision::Allowed);
    let st = state.lock().unwrap();
    assert_eq!(st.virtual_mic_frames.len(), 1);
    assert!(
        st.virtual_mic_frames[0].iter().all(|&b| b == 0),
        "mic_volume_pct=0 时应输出全零静音"
    );
}

#[test]
fn silence_gate_suppresses_initial_and_sustained_silence_with_hangover_and_instant_wake() {
    let mut gate = SilenceGate::new(8, 3);
    let silent = make_tone_pcm(AUDIO_PCM_10MS_BYTES, 0);
    let low_noise = make_tone_pcm(AUDIO_PCM_10MS_BYTES, 6);
    let speech = make_tone_pcm(AUDIO_PCM_10MS_BYTES, 1_500);

    // 初始静音与低于门限的极低底噪不外发
    assert_eq!(
        gate.evaluate_frame(&silent),
        SilenceGateDecision::SuppressSilence
    );
    assert_eq!(
        gate.evaluate_frame(&low_noise),
        SilenceGateDecision::SuppressSilence
    );
    assert!(!gate.is_active());

    // 出现有效声音立即零延迟恢复放行
    assert_eq!(gate.evaluate_frame(&speech), SilenceGateDecision::Send);
    assert!(gate.is_active());

    // 进入静音后保持 3 帧尾音防止字尾截断爆音，第 4 帧起暂停发包
    assert_eq!(gate.evaluate_frame(&silent), SilenceGateDecision::Send);
    assert_eq!(gate.evaluate_frame(&silent), SilenceGateDecision::Send);
    assert_eq!(gate.evaluate_frame(&silent), SilenceGateDecision::Send);
    assert!(!gate.is_active());
    assert_eq!(
        gate.evaluate_frame(&silent),
        SilenceGateDecision::SuppressSilence
    );
    assert_eq!(
        gate.evaluate_frame(&silent),
        SilenceGateDecision::SuppressSilence
    );

    // 再次出现声音立刻无缝恢复
    assert_eq!(gate.evaluate_frame(&speech), SilenceGateDecision::Send);
    assert!(gate.is_active());
}

#[test]
fn audio_bridge_enforces_three_output_modes_mic_gain_and_buffer_flush_on_disable_or_stop() {
    let pod = build_pipewire_48khz_s16le_pod().unwrap();
    assert!(!pod.is_empty());

    let gate = Arc::new(MediaSessionGate::new());
    let rec = RecordingAudioBackend::default();
    let state = Arc::clone(&rec.state);
    let mut bridge = AudioBridge::new(Box::new(rec), Arc::clone(&gate));

    // 未授权时启动串流必须被拦截，绝不触发采集或虚拟麦克风
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    bridge.set_streaming_active(true, Some(tx.clone()));
    assert!(!bridge.is_streaming_active());
    assert_eq!(
        bridge.downlink_capture_mode(),
        DownlinkCaptureMode::Disabled
    );

    // 授权后激活串流（默认 Both + mic=true + vol=50）
    let grant = gate.grant();
    let session_gen = grant.generation();
    bridge.set_streaming_active(true, Some(tx));
    assert!(bridge.is_streaming_active());
    assert_eq!(
        bridge.downlink_capture_mode(),
        DownlinkCaptureMode::MonitorDefaultSink
    );
    assert_eq!(
        state.lock().unwrap().downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::MonitorDefaultSink)
    );
    assert_eq!(
        state.lock().unwrap().virtual_mic_configs.last().copied(),
        Some((true, false))
    );

    // Both 模式：非静音帧精确按 1,920 B 放行
    let loud = make_tone_pcm(AUDIO_PCM_10MS_BYTES * 2, 1_200);
    let out_both = bridge.process_pc_downlink_capture(session_gen, &loud);
    assert_eq!(out_both.len(), 2);
    assert!(out_both.iter().all(|f| f.len() == AUDIO_PCM_10MS_BYTES));

    // 切至仅电脑发声（Pc）：暂停采集下发且不向头显发包
    bridge.update_policy_with_volume(AudioOutputMode::Pc, true, 50);
    assert_eq!(
        bridge.downlink_capture_mode(),
        DownlinkCaptureMode::Disabled
    );
    assert_eq!(
        state.lock().unwrap().downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::Disabled)
    );
    assert!(
        bridge
            .process_pc_downlink_capture(session_gen, &loud)
            .is_empty()
    );

    // 切至仅头戴发声（Hmd）：切换为临时虚拟 Audio/Sink 采集模式，正常产出 1,920 B 帧
    bridge.update_policy_with_volume(AudioOutputMode::Hmd, true, 100);
    assert_eq!(
        bridge.downlink_capture_mode(),
        DownlinkCaptureMode::IsolatedVirtualSink
    );
    assert_eq!(
        state.lock().unwrap().downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::IsolatedVirtualSink)
    );
    let out_hmd = bridge.process_pc_downlink_capture(session_gen, &loud);
    assert_eq!(out_hmd.len(), 2);

    // 上行头显麦克风（100% 音量由头显侧控制，PC 侧原样无损透传至虚拟麦克风，绝不二次 2.0x 削波）
    let mic_in = make_tone_pcm(AUDIO_PCM_10MS_BYTES, 20_000);
    let dec = bridge.ingest_headset_mic_pcm(session_gen, &mic_in).unwrap();
    assert_eq!(dec, AudioGateDecision::Allowed);
    assert_eq!(
        bridge.stats().headset_mic_buffered_bytes,
        AUDIO_PCM_10MS_BYTES
    );
    {
        let st = state.lock().unwrap();
        assert_eq!(st.virtual_mic_frames.len(), 1);
        let samples = read_i16_samples(&st.virtual_mic_frames[0]);
        assert!(samples.iter().all(|&s| s == 20_000));
    }

    // 关闭「一体机麦克风」开关：立即清空环形缓冲与虚拟麦克风缓冲并静音，后续帧被拦截
    bridge.update_policy_with_volume(AudioOutputMode::Hmd, false, 100);
    assert_eq!(bridge.stats().headset_mic_buffered_bytes, 0);
    {
        let st = state.lock().unwrap();
        assert!(st.virtual_mic_flushes >= 1);
        assert!(st.virtual_mic_frames.is_empty());
        assert_eq!(st.virtual_mic_configs.last().copied(), Some((true, true)));
    }
    assert_eq!(
        bridge.ingest_headset_mic_pcm(session_gen, &mic_in).unwrap(),
        AudioGateDecision::BlockedByPolicy
    );

    // 重新开麦后调用 stop_all / 断连：立即清空缓冲并停用全部流，撤销授权后拒收旧帧
    bridge.update_policy_with_volume(AudioOutputMode::Both, true, 50);
    assert_eq!(
        bridge.ingest_headset_mic_pcm(session_gen, &mic_in).unwrap(),
        AudioGateDecision::Allowed
    );
    drop(grant);
    bridge.stop_all();
    assert_eq!(bridge.stats().headset_mic_buffered_bytes, 0);
    assert_eq!(
        state.lock().unwrap().downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::Disabled)
    );
    assert_eq!(
        state.lock().unwrap().virtual_mic_configs.last().copied(),
        Some((false, true))
    );
    assert_eq!(
        bridge.ingest_headset_mic_pcm(session_gen, &mic_in).unwrap(),
        AudioGateDecision::BlockedUnauthorized
    );
}

#[test]
fn downlink_audio_pipeline_tracks_silence_and_mode_stats() {
    let mut pipe = DownlinkAudioPipeline::new();
    let loud = make_tone_pcm(AUDIO_PCM_10MS_BYTES, 900);
    let silent = make_tone_pcm(AUDIO_PCM_10MS_BYTES * 30, 0);

    // 空闲态不产出
    assert!(pipe.process_captured_pcm(&loud).is_empty());
    pipe.set_streaming_active(true);
    pipe.set_output_mode(AudioOutputMode::Both);
    assert_eq!(pipe.process_captured_pcm(&loud).len(), 1);

    // 30 帧连续静音中仅前 20 帧（尾音保持窗口）下发，后 10 帧被静音抑制
    let tail = pipe.process_captured_pcm(&silent);
    assert_eq!(tail.len(), 20);
    assert_eq!(pipe.stats().suppressed_silence_frames, 10);
}
