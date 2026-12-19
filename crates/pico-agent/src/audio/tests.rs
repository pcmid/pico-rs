use super::*;

struct FakePwWorkerState {
    spawn_count: usize,
    fail_next_spawn: bool,
    commands_by_worker: Vec<Vec<PwWorkerCommand>>,
    running_flags: Vec<Arc<AtomicBool>>,
}

fn build_fake_pipewire_backend() -> (PipeWireAudioBackend, Arc<Mutex<FakePwWorkerState>>) {
    let gate = Arc::new(MediaSessionGate::new());
    let state = Arc::new(Mutex::new(FakePwWorkerState {
        spawn_count: 0,
        fail_next_spawn: false,
        commands_by_worker: Vec::new(),
        running_flags: Vec::new(),
    }));
    let state_spawner = Arc::clone(&state);
    let spawner: TestWorkerSpawner = Arc::new(move |_media_gate, mic_ring, mic_muted| {
        let worker_idx = {
            let mut st = state_spawner.lock().unwrap();
            if st.fail_next_spawn {
                st.fail_next_spawn = false;
                return Err(AudioError::Backend(
                    "simulated transient PipeWire spawn failure".to_owned(),
                ));
            }
            let idx = st.spawn_count;
            st.spawn_count += 1;
            st.commands_by_worker.push(Vec::new());
            idx
        };

        pw::init();
        let (cmd_tx, cmd_rx) = pw::channel::channel::<PwWorkerCommand>();
        let running = Arc::new(AtomicBool::new(true));
        state_spawner
            .lock()
            .unwrap()
            .running_flags
            .push(Arc::clone(&running));

        let running_bg = Arc::clone(&running);
        let state_bg = Arc::clone(&state_spawner);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let join_handle = thread::Builder::new()
            .name(format!("test-fake-pw-{worker_idx}"))
            .spawn(move || {
                let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
                let ml_quit = mainloop.clone();
                let _attached = cmd_rx.attach(mainloop.loop_(), move |cmd| {
                    let is_quit = matches!(cmd, PwWorkerCommand::Quit);
                    state_bg.lock().unwrap().commands_by_worker[worker_idx].push(cmd);
                    if is_quit {
                        ml_quit.quit();
                    }
                });
                let running_timer = Arc::clone(&running_bg);
                let ml_timer = mainloop.clone();
                let watchdog = mainloop.loop_().add_timer(move |_| {
                    if !running_timer.load(Ordering::Acquire) {
                        ml_timer.quit();
                    }
                });
                let _ = watchdog.update_timer(
                    Some(Duration::from_millis(5)),
                    Some(Duration::from_millis(5)),
                );
                let _ = ready_tx.send(());
                mainloop.run();
                running_bg.store(false, Ordering::Release);
            })
            .unwrap();
        ready_rx.recv().unwrap();

        Ok(PwWorkerHandle {
            cmd_tx,
            mic_ring,
            mic_muted,
            running,
            join_handle: Some(join_handle),
        })
    });
    (
        PipeWireAudioBackend::new_with_test_spawner(gate, spawner),
        state,
    )
}

fn wait_for_worker_commands<F>(state: &Arc<Mutex<FakePwWorkerState>>, idx: usize, pred: F)
where
    F: Fn(&[PwWorkerCommand]) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some(cmds) = state.lock().unwrap().commands_by_worker.get(idx)
            && pred(cmds)
        {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "timed out waiting for worker #{idx} commands; observed={:?}",
        state.lock().unwrap().commands_by_worker.get(idx)
    );
}

#[test]
fn pipewire_backend_same_channel_renegotiation_is_idempotent_and_rt_frames_are_fixed_size() {
    let (mut backend, state) = build_fake_pipewire_backend();

    let (tx1, mut rx1) = tokio::sync::mpsc::channel::<PcmFrame10ms>(64);
    backend
        .configure_downlink_capture(DownlinkCaptureMode::IsolatedVirtualSink, Some(tx1.clone()))
        .unwrap();
    wait_for_worker_commands(&state, 0, |cmds| {
        cmds.iter().any(|c| {
            matches!(
                c,
                PwWorkerCommand::ConfigureDownlink {
                    mode: DownlinkCaptureMode::IsolatedVirtualSink,
                    pcm_tx: Some(_),
                }
            )
        })
    });

    // 模拟 RT_PROCESS 回调推入跨 quantum 切片（1000 B + 920 B + 1920 B）
    {
        let worker_tx = state.lock().unwrap().commands_by_worker[0]
            .iter()
            .find_map(|c| match c {
                PwWorkerCommand::ConfigureDownlink { pcm_tx, .. } => pcm_tx.clone(),
                _ => None,
            })
            .unwrap();
        let mut pending = [0u8; PCM_FRAME_BYTES_10MS];
        let mut pending_len = 0usize;
        push_rt_pcm_slice_to_10ms_channel(
            &mut pending,
            &mut pending_len,
            &[0x11u8; 1000],
            &worker_tx,
        );
        assert!(rx1.try_recv().is_err());
        push_rt_pcm_slice_to_10ms_channel(
            &mut pending,
            &mut pending_len,
            &[0x22u8; 920],
            &worker_tx,
        );
        let f1 = rx1.try_recv().unwrap();
        assert_eq!(&f1[..1000], &[0x11u8; 1000]);
        assert_eq!(&f1[1000..], &[0x22u8; 920]);
        push_rt_pcm_slice_to_10ms_channel(
            &mut pending,
            &mut pending_len,
            &[0x33u8; PCM_FRAME_BYTES_10MS],
            &worker_tx,
        );
        assert_eq!(rx1.try_recv().unwrap(), [0x33u8; PCM_FRAME_BYTES_10MS]);
    }

    // 同通道同模式重复重协商绝不重新下发 ConfigureDownlink 重建虚拟 Sink
    backend
        .configure_downlink_capture(DownlinkCaptureMode::IsolatedVirtualSink, Some(tx1))
        .unwrap();
    thread::sleep(Duration::from_millis(30));
    let st = state.lock().unwrap();
    assert_eq!(st.spawn_count, 1);
    let hmd_configures = st.commands_by_worker[0]
        .iter()
        .filter(|c| {
            matches!(
                c,
                PwWorkerCommand::ConfigureDownlink {
                    mode: DownlinkCaptureMode::IsolatedVirtualSink,
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        hmd_configures, 1,
        "same-mode same-channel renegotiation must never tear down and recreate PipeWire virtual sink"
    );
}

#[test]
fn pipewire_backend_rebuilds_exited_worker_and_resyncs_active_streams() {
    let (mut backend, state) = build_fake_pipewire_backend();

    let (tx1, _rx1) = tokio::sync::mpsc::channel::<PcmFrame10ms>(8);
    backend
        .configure_downlink_capture(DownlinkCaptureMode::IsolatedVirtualSink, Some(tx1))
        .unwrap();
    backend.configure_virtual_mic(true, false).unwrap();
    wait_for_worker_commands(&state, 0, |cmds| cmds.len() >= 2);
    assert_eq!(state.lock().unwrap().spawn_count, 1);

    // 模拟 PipeWire 后台工作线程异常退出（running -> false）
    state.lock().unwrap().running_flags[0].store(false, Ordering::Release);
    thread::sleep(Duration::from_millis(25));
    assert!(!backend.has_live_worker());

    // 再次调用 configure_virtual_mic(true, false) 必须检测到已退出线程、重建 worker #1 并同时恢复下行与虚拟麦流
    backend.configure_virtual_mic(true, false).unwrap();
    wait_for_worker_commands(&state, 1, |cmds| {
        let has_downlink = cmds.iter().any(|c| {
            matches!(
                c,
                PwWorkerCommand::ConfigureDownlink {
                    mode: DownlinkCaptureMode::IsolatedVirtualSink,
                    pcm_tx: Some(_),
                }
            )
        });
        let has_mic = cmds
            .iter()
            .any(|c| matches!(c, PwWorkerCommand::ConfigureVirtualMic { active: true }));
        has_downlink && has_mic
    });
    assert_eq!(state.lock().unwrap().spawn_count, 2);
    assert_eq!(
        backend.downlink_capture_mode(),
        DownlinkCaptureMode::IsolatedVirtualSink
    );
    assert!(backend.is_virtual_mic_active());

    // 模拟再次退出且首次重建瞬态失败，随后重试成功仍能完整恢复双流并带入新 sender
    state.lock().unwrap().running_flags[1].store(false, Ordering::Release);
    state.lock().unwrap().fail_next_spawn = true;
    thread::sleep(Duration::from_millis(25));
    let (tx2, mut rx2) = tokio::sync::mpsc::channel::<PcmFrame10ms>(8);
    assert!(
        backend
            .configure_downlink_capture(
                DownlinkCaptureMode::IsolatedVirtualSink,
                Some(tx2.clone()),
            )
            .is_err()
    );
    assert!(!backend.has_live_worker());

    backend
        .configure_downlink_capture(DownlinkCaptureMode::IsolatedVirtualSink, Some(tx2))
        .unwrap();
    wait_for_worker_commands(&state, 2, |cmds| {
        let has_downlink = cmds.iter().any(|c| {
            matches!(
                c,
                PwWorkerCommand::ConfigureDownlink {
                    mode: DownlinkCaptureMode::IsolatedVirtualSink,
                    pcm_tx: Some(_),
                }
            )
        });
        let has_mic = cmds
            .iter()
            .any(|c| matches!(c, PwWorkerCommand::ConfigureVirtualMic { active: true }));
        has_downlink && has_mic
    });
    assert_eq!(state.lock().unwrap().spawn_count, 3);
    let worker_tx = state.lock().unwrap().commands_by_worker[2]
        .iter()
        .find_map(|c| match c {
            PwWorkerCommand::ConfigureDownlink { pcm_tx, .. } => pcm_tx.clone(),
            _ => None,
        })
        .unwrap();
    worker_tx.try_send([9u8; PCM_FRAME_BYTES_10MS]).unwrap();
    assert_eq!(rx2.try_recv().unwrap(), [9u8; PCM_FRAME_BYTES_10MS]);
}

#[test]
fn hmd_route_tracker_preserves_saved_sink_across_same_mode_virtual_sink_recreate() {
    let mut tracker = HmdRouteTracker::new();
    tracker.on_metadata_bound();
    tracker.on_default_sink_property(Some(r#"{"name":"alsa_output.pci-speakers"}"#));
    assert_eq!(
        tracker.on_metadata_initial_sync_done(false),
        HmdMetadataAction::None
    );

    tracker.on_enter_hmd_mode();
    assert_eq!(
        tracker.on_virtual_sink_ready(true),
        HmdMetadataAction::SetVirtualSink(format!(
            r#"{{"name":"{PIPEWIRE_VIRTUAL_SINK_NODE_NAME}"}}"#
        ))
    );
    tracker.on_default_sink_property(Some(&format!(
        r#"{{"name":"{PIPEWIRE_VIRTUAL_SINK_NODE_NAME}"}}"#
    )));
    assert_eq!(
        tracker.phase(),
        &HmdRoutePhase::Confirmed {
            saved_sink: Some(r#"{"name":"alsa_output.pci-speakers"}"#.to_owned()),
        }
    );

    // 同模式替换 pcm_tx 重建虚拟 Sink：先进入保留 saved_sink 的 PendingBind，
    // 即使旧虚拟 Sink 断开瞬间收到临时回切或空值事件，也不会误判为 ExternallyOverridden 或冲掉原 saved_sink。
    tracker.on_recreate_hmd_virtual_sink();
    assert_eq!(tracker.phase(), &HmdRoutePhase::PendingBind);
    tracker.on_default_sink_property(None);
    assert_eq!(tracker.phase(), &HmdRoutePhase::PendingBind);

    // 新虚拟 Sink 80ms 预热完成后重新设路由，且仍携带最初保存的外部物理扬声器。
    assert_eq!(
        tracker.on_virtual_sink_ready(true),
        HmdMetadataAction::SetVirtualSink(format!(
            r#"{{"name":"{PIPEWIRE_VIRTUAL_SINK_NODE_NAME}"}}"#
        ))
    );
    assert_eq!(
        tracker.phase(),
        &HmdRoutePhase::Requested {
            saved_sink: Some(r#"{"name":"alsa_output.pci-speakers"}"#.to_owned()),
        }
    );
    assert_eq!(
        tracker.restore_if_routed(),
        HmdMetadataAction::RestoreSink(Some(r#"{"name":"alsa_output.pci-speakers"}"#.to_owned()))
    );
}
