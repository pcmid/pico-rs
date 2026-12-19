use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use pipewire as pw;
use pipewire::spa::pod::Pod;
use pipewire::spa::utils::Direction;

use crate::media_gate::MediaSessionGate;

use super::pipeline::{
    AUDIO_FRAME_STRIDE_BYTES, AUDIO_PCM_10MS_FRAMES, AudioError, DownlinkCaptureMode,
    HMD_RESTORE_SYNC_QUIT_TIMEOUT, HMD_ROUTE_APPLY_DELAY, PCM_FRAME_BYTES_10MS,
    PIPEWIRE_VIRTUAL_MIC_NODE_DESC, PIPEWIRE_VIRTUAL_MIC_NODE_NAME,
    PIPEWIRE_VIRTUAL_SINK_NODE_DESC, PIPEWIRE_VIRTUAL_SINK_NODE_NAME, PcmFrame10ms,
};
use super::pipewire_backend::{
    ActiveStream, BoundDefaultMetadata, HmdRoutingState, PwWorkerCommand, PwWorkerHandle,
    schedule_restore_sync,
};
use super::routing::{
    QuitFlushDecision, RestoreFlushTracker, build_pipewire_48khz_s16le_pod,
    fill_pcm_from_ring_nonblocking, push_rt_pcm_slice_to_10ms_channel,
};

pub(super) fn spawn_pipewire_worker(
    media_gate: Arc<MediaSessionGate>,
    mic_ring: Arc<Mutex<VecDeque<u8>>>,
    mic_muted: Arc<AtomicBool>,
) -> Result<PwWorkerHandle, AudioError> {
    let format_pod_bytes = build_pipewire_48khz_s16le_pod()?;
    let (cmd_tx, cmd_rx) = pw::channel::channel::<PwWorkerCommand>();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let running = Arc::new(AtomicBool::new(true));
    let running_thread = Arc::clone(&running);
    let mic_ring_thread = Arc::clone(&mic_ring);
    let mic_muted_thread = Arc::clone(&mic_muted);

    let join_handle = thread::Builder::new()
        .name("pico-pw-audio".to_owned())
        .spawn(move || {
            pw::init();
            let mainloop = match pw::main_loop::MainLoopRc::new(None) {
                Ok(m) => m,
                Err(err) => {
                    running_thread.store(false, Ordering::Release);
                    let _ =
                        ready_tx.send(Err(format!("failed to create PipeWire MainLoop: {err}")));
                    return;
                }
            };
            let context = match pw::context::ContextRc::new(&mainloop, None) {
                Ok(c) => c,
                Err(err) => {
                    running_thread.store(false, Ordering::Release);
                    let _ = ready_tx.send(Err(format!("failed to create PipeWire Context: {err}")));
                    return;
                }
            };
            let core = match context.connect_rc(None) {
                Ok(c) => c,
                Err(err) => {
                    running_thread.store(false, Ordering::Release);
                    let _ = ready_tx.send(Err(format!("failed to connect PipeWire Core: {err}")));
                    return;
                }
            };

            let hmd_routing = Rc::new(RefCell::new(HmdRoutingState::new()));
            let downlink_mode_state = Rc::new(RefCell::new(DownlinkCaptureMode::Disabled));
            let metadata_init_sync_seq: Rc<RefCell<Option<i32>>> = Rc::new(RefCell::new(None));
            let restore_flush = Rc::new(RefCell::new(RestoreFlushTracker::new()));
            let quit_sync_deadline: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));

            // 监听 core `done` 事件：
            // 1) 确认 `default` metadata 绑定后的初始属性全量投递完毕，若有挂起的 HMD 切流则立即补切；
            // 2) 确认退出前 `default.audio.sink` 恢复写操作已被 PipeWire 服务端接收后再退出主循环。
            let core_done_meta_seq = Rc::clone(&metadata_init_sync_seq);
            let core_done_routing = Rc::clone(&hmd_routing);
            let core_done_mode = Rc::clone(&downlink_mode_state);
            let core_done_flush = Rc::clone(&restore_flush);
            let core_done_quit_deadline = Rc::clone(&quit_sync_deadline);
            let ml_done = mainloop.clone();
            let _core_listener = core
                .add_listener_local()
                .done(move |id, seq| {
                    if id != pw::core::PW_ID_CORE {
                        return;
                    }
                    let seq_i32 = seq.seq();
                    if *core_done_meta_seq.borrow() == Some(seq_i32) {
                        *core_done_meta_seq.borrow_mut() = None;
                        let is_hmd =
                            *core_done_mode.borrow() == DownlinkCaptureMode::IsolatedVirtualSink;
                        let action = core_done_routing
                            .borrow_mut()
                            .tracker
                            .on_metadata_initial_sync_done(is_hmd);
                        let _ = core_done_routing.borrow().execute_action(action);
                    }
                    if core_done_flush.borrow_mut().on_core_done(seq_i32) {
                        *core_done_quit_deadline.borrow_mut() = None;
                        ml_done.quit();
                    }
                })
                .register();

            let registry_opt = core.get_registry_rc().ok();
            let _registry_listener = registry_opt.as_ref().map(|registry| {
                let reg_clone = registry.clone();
                let core_reg = core.clone();
                let routing_ref = Rc::clone(&hmd_routing);
                let meta_seq_ref = Rc::clone(&metadata_init_sync_seq);
                let mode_ref = Rc::clone(&downlink_mode_state);
                registry
                    .add_listener_local()
                    .global(move |global| {
                        if global.type_ != pw::types::ObjectType::Metadata {
                            return;
                        }
                        let is_default_meta = global
                            .props
                            .as_ref()
                            .and_then(|p| p.get("metadata.name"))
                            .is_some_and(|name| name == "default");
                        if !is_default_meta {
                            return;
                        }
                        let Ok(metadata) = reg_clone.bind::<pw::metadata::Metadata, _>(global)
                        else {
                            return;
                        };
                        let routing_cb = Rc::clone(&routing_ref);
                        let listener = metadata
                            .add_listener_local()
                            .property(move |subject, key, _type, value| {
                                if subject == 0 && key == Some("default.audio.sink") {
                                    routing_cb
                                        .borrow_mut()
                                        .tracker
                                        .on_default_sink_property(value);
                                }
                                0
                            })
                            .register();
                        {
                            let mut routing = routing_ref.borrow_mut();
                            routing.default_metadata = Some(BoundDefaultMetadata {
                                _listener: listener,
                                metadata,
                            });
                            routing.tracker.on_metadata_bound();
                        }
                        match core_reg.sync(0) {
                            Ok(seq) => {
                                *meta_seq_ref.borrow_mut() = Some(seq.seq());
                            }
                            Err(_) => {
                                let is_hmd =
                                    *mode_ref.borrow() == DownlinkCaptureMode::IsolatedVirtualSink;
                                let action = routing_ref
                                    .borrow_mut()
                                    .tracker
                                    .on_metadata_initial_sync_done(is_hmd);
                                let _ = routing_ref.borrow().execute_action(action);
                            }
                        }
                    })
                    .register()
            });

            let downlink_slot: Rc<RefCell<Option<ActiveStream>>> = Rc::new(RefCell::new(None));
            let virtual_mic_slot: Rc<RefCell<Option<ActiveStream>>> = Rc::new(RefCell::new(None));

            // 一次性延迟截止时间：
            // 1) HMD 虚拟 Sink 创建并经 WirePlumber 扫描后触发瞬态 `default.audio.sink` 路由；
            // 2) `Quit` 等待恢复 `core.sync(0)` 确认的 200 ms 兜底超时防卡死。
            let hmd_route_deadline: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
            let timer_mode = Rc::clone(&downlink_mode_state);
            let timer_routing = Rc::clone(&hmd_routing);
            let timer_hmd_deadline = Rc::clone(&hmd_route_deadline);
            let timer_quit_deadline = Rc::clone(&quit_sync_deadline);
            let timer_flush = Rc::clone(&restore_flush);
            let ml_timer = mainloop.clone();
            let lifecycle_timer = mainloop.loop_().add_timer(move |_| {
                let now = Instant::now();
                let hmd_due = timer_hmd_deadline
                    .borrow()
                    .is_some_and(|deadline| now >= deadline);
                if hmd_due {
                    *timer_hmd_deadline.borrow_mut() = None;
                    let is_hmd = *timer_mode.borrow() == DownlinkCaptureMode::IsolatedVirtualSink;
                    let action = timer_routing
                        .borrow_mut()
                        .tracker
                        .on_virtual_sink_ready(is_hmd);
                    let _ = timer_routing.borrow().execute_action(action);
                }
                let quit_due = timer_quit_deadline
                    .borrow()
                    .is_some_and(|deadline| now >= deadline);
                if quit_due {
                    *timer_quit_deadline.borrow_mut() = None;
                    if timer_flush.borrow_mut().on_quit_timeout() {
                        tracing::warn!(
                            target: super::LOG_TARGET,
                            "timed out waiting for PipeWire core.sync confirmation after default.audio.sink restore; exiting audio loop"
                        );
                        ml_timer.quit();
                    }
                }
            });
            let _ = lifecycle_timer.update_timer(
                Some(Duration::from_millis(20)),
                Some(Duration::from_millis(20)),
            );

            let ml_quit = mainloop.clone();
            let core_cmd = core.clone();
            let downlink_cmd = Rc::clone(&downlink_slot);
            let downlink_mode_cmd = Rc::clone(&downlink_mode_state);
            let virtual_mic_cmd = Rc::clone(&virtual_mic_slot);
            let routing_cmd = Rc::clone(&hmd_routing);
            let hmd_deadline_cmd = Rc::clone(&hmd_route_deadline);
            let quit_deadline_cmd = Rc::clone(&quit_sync_deadline);
            let flush_cmd = Rc::clone(&restore_flush);
            let gate_root = Arc::clone(&media_gate);

            let _cmd_attached = cmd_rx.attach(mainloop.loop_(), move |cmd| match cmd {
                PwWorkerCommand::ConfigureDownlink { mode, pcm_tx } => {
                    let prev_mode = *downlink_mode_cmd.borrow();
                    if prev_mode == mode && mode == DownlinkCaptureMode::Disabled {
                        return;
                    }
                    let same_mode_hmd_rebuild = prev_mode
                        == DownlinkCaptureMode::IsolatedVirtualSink
                        && mode == DownlinkCaptureMode::IsolatedVirtualSink;
                    if prev_mode != mode || same_mode_hmd_rebuild {
                        *hmd_deadline_cmd.borrow_mut() = None;
                    }
                    // 切出 HMD 独占虚拟 Sink（或同模式传入空通道停流）前立即恢复瞬态 default.audio.sink 并挂接 core.sync(0) 刷写确认。
                    if prev_mode == DownlinkCaptureMode::IsolatedVirtualSink
                        && (mode != DownlinkCaptureMode::IsolatedVirtualSink || pcm_tx.is_none())
                    {
                        let action = routing_cmd.borrow_mut().tracker.restore_if_routed();
                        if routing_cmd.borrow().execute_action(action) {
                            schedule_restore_sync(&core_cmd, &flush_cmd);
                        }
                    } else if same_mode_hmd_rebuild {
                        // 在断开旧虚拟 Sink 前先把状态机切回保留 `saved_sink` 的 `PendingBind`，
                        // 避免旧 Sink 销毁引发的回切属性事件将状态误标为 `ExternallyOverridden`。
                        routing_cmd
                            .borrow_mut()
                            .tracker
                            .on_recreate_hmd_virtual_sink();
                    }
                    if let Some(old) = downlink_cmd.borrow_mut().take() {
                        let _ = old.stream.disconnect();
                    }
                    *downlink_mode_cmd.borrow_mut() = if pcm_tx.is_some() {
                        mode
                    } else {
                        DownlinkCaptureMode::Disabled
                    };

                    match (mode, pcm_tx) {
                        (DownlinkCaptureMode::Disabled, _) | (_, None) => {}
                        (DownlinkCaptureMode::MonitorDefaultSink, Some(tx)) => {
                            if let Some(active) = create_downlink_monitor_stream(
                                &core_cmd,
                                &format_pod_bytes,
                                tx,
                                Arc::clone(&gate_root),
                            ) {
                                *downlink_cmd.borrow_mut() = Some(active);
                                tracing::info!(
                                    target: super::LOG_TARGET,
                                    "started PipeWire downlink monitor capture stream (mode=Both)"
                                );
                            }
                        }
                        (DownlinkCaptureMode::IsolatedVirtualSink, Some(tx)) => {
                            if let Some(active) = create_downlink_virtual_sink_stream(
                                &core_cmd,
                                &format_pod_bytes,
                                tx,
                                Arc::clone(&gate_root),
                            ) {
                                *downlink_cmd.borrow_mut() = Some(active);
                                if !same_mode_hmd_rebuild {
                                    routing_cmd.borrow_mut().tracker.on_enter_hmd_mode();
                                }
                                // 首次进入或同模式替换通道重建虚拟 Sink 后，均需等待 WirePlumber 扫描完新节点再设瞬态默认输出。
                                *hmd_deadline_cmd.borrow_mut() =
                                    Some(Instant::now() + HMD_ROUTE_APPLY_DELAY);
                                tracing::info!(
                                    target: super::LOG_TARGET,
                                    sink = PIPEWIRE_VIRTUAL_SINK_NODE_NAME,
                                    "started PipeWire virtual Audio/Sink capture stream (mode=Hmd)"
                                );
                            } else {
                                *downlink_mode_cmd.borrow_mut() = DownlinkCaptureMode::Disabled;
                                let action = routing_cmd.borrow_mut().tracker.restore_if_routed();
                                if routing_cmd.borrow().execute_action(action) {
                                    schedule_restore_sync(&core_cmd, &flush_cmd);
                                }
                            }
                        }
                    }
                }
                PwWorkerCommand::ConfigureVirtualMic { active } => {
                    if !active {
                        if let Some(mic) = virtual_mic_cmd.borrow_mut().take() {
                            let _ = mic.stream.disconnect();
                            tracing::info!(
                                target: super::LOG_TARGET,
                                node = PIPEWIRE_VIRTUAL_MIC_NODE_NAME,
                                "stopped PipeWire virtual headset microphone source"
                            );
                        }
                        return;
                    }
                    if virtual_mic_cmd.borrow().is_some() {
                        return;
                    }
                    if let Some(mic) = create_virtual_mic_source_stream(
                        &core_cmd,
                        &format_pod_bytes,
                        Arc::clone(&mic_ring_thread),
                        Arc::clone(&mic_muted_thread),
                        Arc::clone(&gate_root),
                    ) {
                        *virtual_mic_cmd.borrow_mut() = Some(mic);
                        tracing::info!(
                            target: super::LOG_TARGET,
                            node = PIPEWIRE_VIRTUAL_MIC_NODE_NAME,
                            "started PipeWire virtual headset microphone Audio/Source"
                        );
                    }
                }
                PwWorkerCommand::Quit => {
                    *hmd_deadline_cmd.borrow_mut() = None;
                    let action = routing_cmd.borrow_mut().tracker.restore_if_routed();
                    let restored_now = routing_cmd.borrow().execute_action(action);
                    if let Some(s) = downlink_cmd.borrow_mut().take() {
                        let _ = s.stream.disconnect();
                    }
                    if let Some(s) = virtual_mic_cmd.borrow_mut().take() {
                        let _ = s.stream.disconnect();
                    }
                    *downlink_mode_cmd.borrow_mut() = DownlinkCaptureMode::Disabled;
                    if restored_now {
                        schedule_restore_sync(&core_cmd, &flush_cmd);
                    }
                    match flush_cmd.borrow_mut().on_quit_requested() {
                        QuitFlushDecision::QuitNow => {
                            *quit_deadline_cmd.borrow_mut() = None;
                            ml_quit.quit();
                        }
                        QuitFlushDecision::WaitForSync => {
                            *quit_deadline_cmd.borrow_mut() =
                                Some(Instant::now() + HMD_RESTORE_SYNC_QUIT_TIMEOUT);
                        }
                    }
                }
            });

            let _ = ready_tx.send(Ok(()));
            mainloop.run();

            // 主循环退出兜底清理，确保宿主机音频路由零残留。
            let fallback_action = hmd_routing.borrow_mut().tracker.restore_if_routed();
            let _ = hmd_routing.borrow().execute_action(fallback_action);
            if let Some(s) = downlink_slot.borrow_mut().take() {
                let _ = s.stream.disconnect();
            }
            if let Some(s) = virtual_mic_slot.borrow_mut().take() {
                let _ = s.stream.disconnect();
            }
            running_thread.store(false, Ordering::Release);
        })
        .map_err(|err| {
            AudioError::Backend(format!("failed to spawn PipeWire worker thread: {err}"))
        })?;

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(PwWorkerHandle {
            cmd_tx,
            mic_ring,
            mic_muted,
            running,
            join_handle: Some(join_handle),
        }),
        Ok(Err(msg)) => {
            let _ = join_handle.join();
            Err(AudioError::Backend(msg))
        }
        Err(_) => {
            let _ = join_handle.join();
            Err(AudioError::Backend(
                "PipeWire worker thread exited abnormally during initialization".to_owned(),
            ))
        }
    }
}

fn create_downlink_monitor_stream(
    core: &pw::core::CoreRc,
    format_pod_bytes: &[u8],
    pcm_tx: tokio::sync::mpsc::Sender<PcmFrame10ms>,
    media_gate: Arc<MediaSessionGate>,
) -> Option<ActiveStream> {
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        *pw::keys::APP_NAME => "pico-agent",
        *pw::keys::NODE_NAME => "pico-downlink-capture",
        *pw::keys::NODE_DESCRIPTION => "PICO Audio Capture",
        *pw::keys::STREAM_CAPTURE_SINK => "true",
        *pw::keys::AUDIO_CHANNELS => "2",
        "audio.position" => "[ FL FR ]",
        *pw::keys::NODE_LATENCY => "480/48000",
    };
    let stream = pw::stream::StreamRc::new(core.clone(), "pico-downlink-capture", props).ok()?;
    let mut pending = [0u8; PCM_FRAME_BYTES_10MS];
    let mut pending_len = 0usize;
    let listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, _| {
            let Some(mut pw_buf) = stream.dequeue_buffer() else {
                return;
            };
            if media_gate.current_authorized_gen() == 0 {
                pending_len = 0;
                return;
            }
            let datas = pw_buf.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let size = data.chunk().size() as usize;
            let offset = data.chunk().offset() as usize;
            if let Some(slice) = data.data()
                && offset.saturating_add(size) <= slice.len()
                && size > 0
            {
                push_rt_pcm_slice_to_10ms_channel(
                    &mut pending,
                    &mut pending_len,
                    &slice[offset..offset + size],
                    &pcm_tx,
                );
            }
        })
        .register()
        .ok()?;
    let flags = pw::stream::StreamFlags::AUTOCONNECT
        | pw::stream::StreamFlags::MAP_BUFFERS
        | pw::stream::StreamFlags::RT_PROCESS;
    if let Some(pod) = Pod::from_bytes(format_pod_bytes) {
        let mut params = [pod];
        if let Err(err) = stream.connect(Direction::Input, None, flags, &mut params) {
            tracing::warn!(
                target: super::LOG_TARGET,
                ?err,
                "failed to connect PipeWire downlink monitor capture stream"
            );
            return None;
        }
    }
    Some(ActiveStream {
        _listener: listener,
        stream,
    })
}

fn create_downlink_virtual_sink_stream(
    core: &pw::core::CoreRc,
    format_pod_bytes: &[u8],
    pcm_tx: tokio::sync::mpsc::Sender<PcmFrame10ms>,
    media_gate: Arc<MediaSessionGate>,
) -> Option<ActiveStream> {
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CLASS => "Audio/Sink",
        *pw::keys::APP_NAME => "pico-agent",
        *pw::keys::NODE_NAME => PIPEWIRE_VIRTUAL_SINK_NODE_NAME,
        *pw::keys::NODE_DESCRIPTION => PIPEWIRE_VIRTUAL_SINK_NODE_DESC,
        *pw::keys::NODE_VIRTUAL => "true",
        *pw::keys::NODE_ALWAYS_PROCESS => "true",
        *pw::keys::AUDIO_CHANNELS => "2",
        "audio.position" => "[ FL FR ]",
        *pw::keys::NODE_LATENCY => "480/48000",
    };
    let stream =
        pw::stream::StreamRc::new(core.clone(), PIPEWIRE_VIRTUAL_SINK_NODE_NAME, props).ok()?;
    let mut pending = [0u8; PCM_FRAME_BYTES_10MS];
    let mut pending_len = 0usize;
    let listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, _| {
            let Some(mut pw_buf) = stream.dequeue_buffer() else {
                return;
            };
            if media_gate.current_authorized_gen() == 0 {
                pending_len = 0;
                return;
            }
            let datas = pw_buf.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let size = data.chunk().size() as usize;
            let offset = data.chunk().offset() as usize;
            if let Some(slice) = data.data()
                && offset.saturating_add(size) <= slice.len()
                && size > 0
            {
                push_rt_pcm_slice_to_10ms_channel(
                    &mut pending,
                    &mut pending_len,
                    &slice[offset..offset + size],
                    &pcm_tx,
                );
            }
        })
        .register()
        .ok()?;
    let flags = pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS;
    if let Some(pod) = Pod::from_bytes(format_pod_bytes) {
        let mut params = [pod];
        if let Err(err) = stream.connect(Direction::Input, None, flags, &mut params) {
            tracing::warn!(
                target: super::LOG_TARGET,
                ?err,
                "failed to connect PipeWire virtual Audio/Sink downlink stream"
            );
            return None;
        }
    }
    Some(ActiveStream {
        _listener: listener,
        stream,
    })
}

fn create_virtual_mic_source_stream(
    core: &pw::core::CoreRc,
    format_pod_bytes: &[u8],
    mic_ring: Arc<Mutex<VecDeque<u8>>>,
    mic_muted: Arc<AtomicBool>,
    media_gate: Arc<MediaSessionGate>,
) -> Option<ActiveStream> {
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CLASS => "Audio/Source",
        *pw::keys::APP_NAME => "pico-agent",
        *pw::keys::NODE_NAME => PIPEWIRE_VIRTUAL_MIC_NODE_NAME,
        *pw::keys::NODE_DESCRIPTION => PIPEWIRE_VIRTUAL_MIC_NODE_DESC,
        *pw::keys::NODE_VIRTUAL => "true",
        *pw::keys::AUDIO_CHANNELS => "2",
        "audio.position" => "[ FL FR ]",
        *pw::keys::NODE_LATENCY => "480/48000",
        // 优先级低于常规物理麦克风，遵守不强行篡改宿主机默认麦克风约定。
        *pw::keys::PRIORITY_SESSION => "500",
    };
    let stream =
        pw::stream::StreamRc::new(core.clone(), PIPEWIRE_VIRTUAL_MIC_NODE_NAME, props).ok()?;
    let listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, _| {
            // 使用 dequeue_raw_buffer 读取 pw_buffer->requested，确保单周期精确产出当前图 quantum 帧数。
            let raw_buf = unsafe { stream.dequeue_raw_buffer() };
            if raw_buf.is_null() {
                return;
            }
            unsafe {
                let spa_buf = (*raw_buf).buffer;
                if !spa_buf.is_null() && (*spa_buf).n_datas > 0 && !(*spa_buf).datas.is_null() {
                    let spa_data = &mut *(*spa_buf).datas;
                    if !spa_data.data.is_null() && spa_data.maxsize > 0 {
                        let max_frames = (spa_data.maxsize as usize) / AUDIO_FRAME_STRIDE_BYTES;
                        let req_frames = (*raw_buf).requested as usize;
                        let target_frames = if req_frames > 0 {
                            req_frames.min(max_frames)
                        } else {
                            AUDIO_PCM_10MS_FRAMES.min(max_frames)
                        };
                        let target_bytes = target_frames * AUDIO_FRAME_STRIDE_BYTES;
                        let dst = std::slice::from_raw_parts_mut(
                            spa_data.data.cast::<u8>(),
                            target_bytes,
                        );

                        let enabled = media_gate.current_authorized_gen() != 0
                            && !mic_muted.load(Ordering::Acquire);
                        let _ = fill_pcm_from_ring_nonblocking(dst, enabled, &mic_ring);

                        if !spa_data.chunk.is_null() {
                            (*spa_data.chunk).offset = 0;
                            (*spa_data.chunk).stride = AUDIO_FRAME_STRIDE_BYTES as i32;
                            (*spa_data.chunk).size = target_bytes as u32;
                        }
                        (*raw_buf).size = target_frames as u64;
                    }
                }
                stream.queue_raw_buffer(raw_buf);
            }
        })
        .register()
        .ok()?;

    // 虚拟麦克风源不设 AUTOCONNECT，等待录音/通话应用按需选择或链接，绝不强行劫持宿主机默认麦克风。
    let flags = pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS;
    if let Some(pod) = Pod::from_bytes(format_pod_bytes) {
        let mut params = [pod];
        if let Err(err) = stream.connect(Direction::Output, None, flags, &mut params) {
            tracing::warn!(
                target: super::LOG_TARGET,
                ?err,
                "failed to connect PipeWire virtual Audio/Source microphone stream"
            );
            return None;
        }
    }
    Some(ActiveStream {
        _listener: listener,
        stream,
    })
}
