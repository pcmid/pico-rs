use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ash::vk;
use bytes::BytesMut;
use pico_agent::abr::AbrSignalSample;
use pico_agent::audio::{
    AUDIO_PCM_10MS_BYTES, AudioError, AudioIoBackend, DownlinkCaptureMode, PcmFrame10ms,
};
use pico_agent::capabilities::{PhysicalDisplayInfo, PhysicalDisplayMode};
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::desktop_capture::{CapturedDesktopFrame, CapturedFrameBacking, DesktopCaptureTier};
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::preprocess::{FramePreprocessPass, PreprocessOutputFormat, UploadedCpuImage};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};
use pico_agent::wireless_stream::DesktopFrameProvider;
use pico_ipc::control::{
    AudioOutputMode, ControlClientMessage, ControlCommand, ControlHandshake, ControlServerMessage,
    DiagnosticLogLevel, HostCapabilities, VideoCodecCapability, VideoEncoderBackendKind,
    encode_control_frame, try_decode_control_frame,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event};
use pico_protocol::config::{HostConnectPolicy, StreamingSettings, VerificationMode};
use pico_protocol::frame::{CHANNEL_DEFAULT_PICO_CONNECT, try_decode_mux_frame};
use pico_protocol::media::split_video_frame_payload;
use pico_protocol::messages::{
    AudioCodecParam, AudioTrack, ConnectionType, ControlTrack, DEFAULT_SESSION_NAME,
    DEFAULT_STREAM_FRAMING_MODE, DesktopStreamingHmdEvent, DisplayResolution,
    DisplayStreamingParam, SessionActionType, SessionParam, SetStreamingSessionParamResponse,
    StartDisplayStreamingRequest, StreamFramingParam, TrackDirection, TransportParam,
    UpdateDesktopStreamingStatisticsEvent, VideoTrack,
};
use pico_protocol::tracking::{SessionControlEvent, decode_session_control_event};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};

use super::harness::*;

// =============================================================================
// 6. 跨特性联合回归：真实 GPU 4K60 并行流水线 + ABR 在线调码率 + 双向音频 +
//    DesktopStreamingHmdEvent / UpdateDesktopStreamingStatistics + 优雅停服排空
// =============================================================================

#[derive(Debug, Default)]
struct JointAudioProbeState {
    downlink_modes: Vec<DownlinkCaptureMode>,
    stop_calls: usize,
}

#[derive(Debug)]
struct JointAudioProbeBackend {
    state: Arc<std::sync::Mutex<JointAudioProbeState>>,
}

impl AudioIoBackend for JointAudioProbeBackend {
    fn is_available(&self) -> bool {
        true
    }
    fn stop_streams(&mut self) {
        self.state.lock().unwrap().stop_calls += 1;
    }
    fn configure_downlink_capture(
        &mut self,
        mode: DownlinkCaptureMode,
        _pcm_tx: Option<mpsc::Sender<PcmFrame10ms>>,
    ) -> Result<(), AudioError> {
        self.state.lock().unwrap().downlink_modes.push(mode);
        Ok(())
    }
}

struct Joint4k60PacedProvider {
    _ctx: Arc<VulkanGpuContext>,
    ring: Vec<UploadedCpuImage>,
    next_idx: usize,
    frame_interval: Duration,
    next_deadline: Instant,
    slow_drop_flag: Arc<AtomicBool>,
    dropped_flag: Arc<AtomicBool>,
}

impl DesktopFrameProvider for Joint4k60PacedProvider {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedDesktopFrame>, String> {
        let now = Instant::now();
        if now < self.next_deadline {
            let wait = self.next_deadline.saturating_duration_since(now);
            if wait > timeout {
                std::thread::sleep(timeout);
                return Ok(None);
            }
            std::thread::sleep(wait);
        }
        let now = Instant::now();
        self.next_deadline = (self.next_deadline + self.frame_interval).max(now);
        let slot = &self.ring[self.next_idx % self.ring.len()];
        self.next_idx = self.next_idx.wrapping_add(1);
        Ok(Some(CapturedDesktopFrame {
            tier: DesktopCaptureTier::ExtImageCopyCapture,
            width: slot.width,
            height: slot.height,
            timestamp_ns: MonotonicNs::now(),
            damage_rects: Vec::new(),
            backing: CapturedFrameBacking::PooledDmaBuf {
                image: slot.image,
                image_view: Some(slot.view),
                vk_format: slot.format,
                swap_rb: false,
                flip_y: false,
                lease: None,
                _keepalive: None,
            },
        }))
    }
}

impl Drop for Joint4k60PacedProvider {
    fn drop(&mut self) {
        if self.slow_drop_flag.load(Ordering::Acquire) {
            // 故意长于 flush_and_close(100ms)，验证 graceful_shutdown_core_transport 先 drain_retiring_workers 再关 TCP
            std::thread::sleep(Duration::from_millis(140));
        }
        self.dropped_flag.store(true, Ordering::Release);
    }
}

#[test]
fn joint_real_gpu_4k60_abr_hmd_telemetry_audio_and_graceful_shutdown() {
    let _gpu_guard = PERF_GPU_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if !ctx.supports_vulkan_video_h265() {
        eprintln!("[skip] 缺少 Vulkan Video HEVC");
        return;
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("构建多线程 Tokio runtime 失败");

    rt.block_on(async {
        let dir = tempfile::tempdir().expect("创建临时隔离目录失败");
        let runtime_paths = RuntimePaths::from_dir(dir.path().join("pico-rs"));
        let gui_sock = runtime_paths.gui_socket();
        let audio_state = Arc::new(std::sync::Mutex::new(JointAudioProbeState::default()));
        let slow_drop_flag = Arc::new(AtomicBool::new(false));
        let slow_drop_for_factory = Arc::clone(&slow_drop_flag);
        let provider_dropped_flag = Arc::new(AtomicBool::new(false));
        let provider_dropped_for_factory = Arc::clone(&provider_dropped_flag);

        let mut cfg = AgentRuntimeConfig::production(runtime_paths);
        cfg.config_file_path = Some(dir.path().join("agent_config.json"));
        cfg.initial_connect_policy = Some(HostConnectPolicy {
            verification_mode: VerificationMode::Guest,
            confirm_wireless_connect: false,
            auto_connect: false,
            auto_km_reverse_control: false,
            ..HostConnectPolicy::default()
        });
        cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        cfg.enable_udp_discovery = false;
        cfg.enable_mdns_discovery = false;
        cfg.enable_ksni_tray = false;
        cfg.enable_host_input_capture = false;
        cfg.ch0_keepalive_interval = Duration::from_secs(60);
        cfg.gui_launch_spec = GuiLaunchSpec {
            program: PathBuf::from("/bin/true"),
            args: Vec::new(),
            env: Vec::new(),
        };
        cfg.swapchain_alloc_mode = SwapchainAllocMode::VulkanOrHeadless { slot_count: 3 };
        cfg.frame_consume_mode = FrameConsumeMode::DeferredAutoDrain;
        cfg.audio_backend = Some(Box::new(JointAudioProbeBackend {
            state: Arc::clone(&audio_state),
        }));
        cfg.clipboard_backend = Some(Box::new(NullClipboardBackend));
        cfg.tray_backend = Some(Box::new(NullTrayBackend));
        cfg.host_capabilities_override = Some(HostCapabilities {
            video_and_memory: pico_ipc::control::VideoAndMemoryCapabilities {
                available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
                supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
                vulkan_external_memory_dma_buf: true,
                vulkan_external_memory_opaque_fd: true,
                vulkan_external_semaphore_fd: true,
            },
            ..HostCapabilities::default()
        });
        cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo {
            display_id: "pico_phys_0".to_owned(),
            connector_name: "DP-2".to_owned(),
            display_name: "DP-2".to_owned(),
            native_width: 3840,
            native_height: 2160,
            logical_width: 3840,
            logical_height: 2160,
            stream_width: 3840,
            stream_height: 2160,
            refresh_hz: 120,
            origin_x: 0,
            origin_y: 0,
            rotation_clockwise_degree: 0,
            main_display: true,
            modes: vec![PhysicalDisplayMode {
                width: 3840,
                height: 2160,
                refresh_hz: 120,
            }],
        }]);
        cfg.shm_name = format!("pico-perf-joint-4k60-abr-{}", std::process::id());
        cfg.desktop_frame_provider_factory = Some(Arc::new(move |gpu_ctx, w, h| {
            let mut uploader =
                FramePreprocessPass::new(Arc::clone(gpu_ctx), 256, 256, PreprocessOutputFormat::Nv12)
                    .map_err(|e| format!("create joint uploader failed: {e}"))?;
            let mut ring = Vec::with_capacity(2);
            for idx in 0..2u32 {
                let rgba = build_dynamic_4k_rgba(w, h, idx + 200);
                let img = uploader
                    .upload_cpu_pixels(&rgba, w, h, w * 4, vk::Format::R8G8B8A8_UNORM)
                    .map_err(|e| format!("upload joint 4k image failed: {e}"))?;
                ring.push(img);
            }
            drop(uploader);
            Ok(Box::new(Joint4k60PacedProvider {
                _ctx: Arc::clone(gpu_ctx),
                ring,
                next_idx: 0,
                frame_interval: Duration::from_nanos(16_666_667),
                next_deadline: Instant::now(),
                slow_drop_flag: Arc::clone(&slow_drop_for_factory),
                dropped_flag: Arc::clone(&provider_dropped_for_factory),
            }))
        }));

        let agent = start_agent_runtime(cfg)
            .await
            .expect("启动联合回归隔离 pico-agent 运行时失败");
        let mut hmd = MockHmd::connect_and_authorize(agent.main_tcp_addr).await;

        // 通过 GUI IPC 开启自动码率（ABR）与头显音频输出模式
        {
            let mut sock = UnixStream::connect(&gui_sock)
                .await
                .expect("连接 gui.sock 发送串流设置失败");
            let hs = ControlClientMessage::Handshake(ControlHandshake {
                client_version: IpcVersion::CURRENT,
                initial_log_level: DiagnosticLogLevel::Warn,
            });
            sock.write_all(&encode_control_frame(&hs).unwrap())
                .await
                .unwrap();
            let mut gbuf = BytesMut::new();
            let mut got_ack = false;
            while !got_ack {
                let mut tmp = [0u8; 4096];
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                gbuf.extend_from_slice(&tmp[..n]);
                while let Some(msg) = try_decode_control_frame::<ControlServerMessage>(&mut gbuf)
                    .unwrap()
                {
                    if matches!(msg, ControlServerMessage::HandshakeAck(_)) {
                        got_ack = true;
                        break;
                    }
                }
            }
            let req = ControlClientMessage::Request {
                request_id: 1,
                command: ControlCommand::UpdateStreamingSettings(StreamingSettings {
                    game_auto_bitrate: true,
                    audio_output: AudioOutputMode::Hmd,
                    ..StreamingSettings::default()
                }),
            };
            sock.write_all(&encode_control_frame(&req).unwrap())
                .await
                .unwrap();
            let mut got_resp = false;
            while !got_resp {
                let mut tmp = [0u8; 4096];
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                gbuf.extend_from_slice(&tmp[..n]);
                while let Some(msg) = try_decode_control_frame::<ControlServerMessage>(&mut gbuf)
                    .unwrap()
                {
                    if let ControlServerMessage::Response {
                        request_id: 1,
                        result,
                    } = msg
                    {
                        assert!(result.is_ok(), "UpdateStreamingSettings failed: {result:?}");
                        got_resp = true;
                        break;
                    }
                }
            }
        }

        // 1) 启动 4K 物理屏串流（请求 120Hz -> 应钳制到 60Hz / 81,920 kbps），同时协商 Ch 0x03 下行音频 + Ch 0x05 视频 + Ch 0x06 控制
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
                request_id: "req-joint-4k60".to_owned(),
                streaming_params: vec![DisplayStreamingParam {
                    display_id: "pico_phys_0".to_owned(),
                    resolution: Some(DisplayResolution {
                        width: 3840.0,
                        height: 2160.0,
                        scale: 1.0,
                    }),
                    frame_rate: 120,
                    bitrate_kbps: 163_840,
                    reason: None,
                    capture_resolution: None,
                }],
            }),
        ))
        .await;

        let mut got_start_resp = false;
        let mut got_set_param_req = false;
        while !(got_start_resp && got_set_param_req) {
            match hmd.recv_next_ch1().await {
                Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(resp)) => {
                    let p = resp.streaming_params.first().expect("缺少协商参数");
                    assert_eq!(p.frame_rate, 60);
                    assert_eq!(p.bitrate_kbps, 81_920);
                    got_start_resp = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req)) => {
                    let sp = req.session_param.as_ref().expect("缺少 session_param");
                    let vt = sp.video_tracks.first().expect("缺少桌面 video_track");
                    let ct = sp.control_track.as_ref().expect("缺少 control_track");
                    let at_spk = sp.audio_tracks.first().expect("缺少 speaker audio_track");
                    hmd.send_ch1(&Ch1EventEnvelope::Auth(
                        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
                            SetStreamingSessionParamResponse {
                                request_id: req.request_id.clone(),
                                action_type: SessionActionType::Desktop.as_i32(),
                                session_param: Some(SessionParam {
                                    session_id: sp.session_id.clone(),
                                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                                    audio_tracks: vec![AudioTrack {
                                        track_id: at_spk.track_id.clone(),
                                        codec_param: Some(AudioCodecParam::default_pcm_48k_stereo()),
                                        transport: Some(TransportParam {
                                            connection_type: ConnectionType::Tcp.as_i32(),
                                            direction: TrackDirection::Recv.as_i32(),
                                            channel_id: 3,
                                        }),
                                        framing: Some(StreamFramingParam {
                                            mode: DEFAULT_STREAM_FRAMING_MODE,
                                        }),
                                    }],
                                    video_tracks: vec![VideoTrack {
                                        track_id: vt.track_id.clone(),
                                        display_or_eye_name: "pico_phys_0".to_owned(),
                                        codec_param: vt.codec_param.clone(),
                                        transport: Some(TransportParam {
                                            connection_type: ConnectionType::Tcp.as_i32(),
                                            direction: TrackDirection::Recv.as_i32(),
                                            channel_id: 5,
                                        }),
                                        framing: vt.framing.clone(),
                                        src_width: 3840,
                                        src_height: 2160,
                                        display_width: 3840,
                                        display_height: 2160,
                                    }],
                                    control_track: Some(ControlTrack {
                                        track_id: ct.track_id.clone(),
                                        transport: Some(TransportParam {
                                            connection_type: ConnectionType::Tcp.as_i32(),
                                            direction: TrackDirection::Duplex.as_i32(),
                                            channel_id: 6,
                                        }),
                                    }),
                                    udp_probe: None,
                                }),
                            },
                        )),
                    ))
                    .await;
                    got_set_param_req = true;
                }
                _ => {}
            }
        }

        // 2) 注入 DesktopStreamingHmdEvent + UpdateDesktopStreamingStatisticsEvent + 下行音频 PCM
        hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DesktopStreamingHmd(
            DesktopStreamingHmdEvent {
                wireless_channel: "149".to_owned(),
                wireless_rssi: "-48".to_owned(),
                wireless_speed: "1201".to_owned(),
                wireless_frequency: "5745".to_owned(),
                usb_type: "USB 3.2".to_owned(),
                usb_speed: "5000".to_owned(),
                display_names: vec!["DP-2".to_owned()],
                display_id: vec!["pico_phys_0".to_owned()],
            },
        )))
        .await;
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::UpdateDesktopStreamingStatistics(UpdateDesktopStreamingStatisticsEvent {
                total_rx_bitrate_kbps: 45_000,
                fps: 60,
                clock_offset_ms: 0,
                latency_or_decode_ms: 6,
                adjusted_ts_delta_ms: 0,
                display_stats: Vec::new(),
                active_flag_or_version: 1,
            }),
        ))
        .await;

        // 触发一帧 10ms 有效音调下行 PCM，验证与 4K60 视频并行经 Ch 0x03 发出
        let mut tone_pcm = Vec::with_capacity(AUDIO_PCM_10MS_BYTES);
        for _ in 0..(AUDIO_PCM_10MS_BYTES / 2) {
            tone_pcm.extend_from_slice(&4000i16.to_le_bytes());
        }
        let (audio_tx, audio_rx) = oneshot::channel();
        agent
            .control_tx
            .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
                pcm: tone_pcm,
                reply: audio_tx,
            })
            .await
            .unwrap();
        let mut audio_sent = audio_rx.await.unwrap();
        let mut saw_audio_ch3 = false;
        let mut last_video_fidx: Option<u32> = None;
        let mut pre_abr_video_frames = 0usize;

        let warmup_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < warmup_deadline && (pre_abr_video_frames < 5 || !saw_audio_ch3) {
            if audio_sent == 0 {
                let mut tone = Vec::with_capacity(AUDIO_PCM_10MS_BYTES);
                for _ in 0..(AUDIO_PCM_10MS_BYTES / 2) {
                    tone.extend_from_slice(&4000i16.to_le_bytes());
                }
                let (tx, rx) = oneshot::channel();
                agent
                    .control_tx
                    .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
                        pcm: tone,
                        reply: tx,
                    })
                    .await
                    .unwrap();
                audio_sent = rx.await.unwrap();
            }
            let frame = hmd.recv_mux().await;
            if frame.channel == 3 && frame.payload.len() == AUDIO_PCM_10MS_BYTES {
                saw_audio_ch3 = true;
            } else if frame.channel == 5 {
                let (hdr, _bs) =
                    split_video_frame_payload(&frame.payload).expect("解析 4K60 视频帧头失败");
                if let Some(prev) = last_video_fidx {
                    assert_eq!(hdr.frame_index, prev + 1);
                }
                last_video_fidx = Some(hdr.frame_index);
                pre_abr_video_frames += 1;
            }
        }
        assert!(saw_audio_ch3, "4K60 串流期间下行 Ch 0x03 音频帧必须正常发出");
        assert!(
            pre_abr_video_frames >= 5,
            "真实 GPU 4K60 工作线程应持续输出 HEVC 帧"
        );
        {
            let ast = audio_state.lock().unwrap();
            assert!(
                ast.downlink_modes
                    .iter()
                    .any(|m| *m != DownlinkCaptureMode::Disabled),
                "音频后端应在桌面串流协商 Ch 0x03 后激活下行采集"
            );
        }

        // 3) L3：桌面 4K60 模式下 ABR 固定禁用，即使注入 8% 丢包也保持原码率上限 81,920 kbps 且不重置 frame_index
        let (abr_tx, abr_rx) = oneshot::channel();
        agent
            .control_tx
            .send(RuntimeControlCommand::EvaluateAbrSample {
                sample: AbrSignalSample {
                    now_ms: 20_000,
                    rtt_us: Some(7_000),
                    window_loss_ratio: 0.08,
                    queue_depth: 0,
                    queue_capacity: 512,
                    queue_dropped_delta: 0,
                    queue_wait_ms: 0,
                },
                reply: abr_tx,
            })
            .await
            .unwrap();
        let decision = abr_rx.await.unwrap();
        assert!(
            !decision.active,
            "Desktop 4K60 mode must keep ABR disabled per official AbrSessionRuntime"
        );
        assert_eq!(decision.ceiling_bitrate_kbps, 81_920);
        assert_eq!(decision.target_bitrate_kbps, 81_920);

        // 验证真实 GPU 4K60 DesktopWirelessWorker 保持 81,920 kbps 且帧号严格连续
        let bitrate_deadline = Instant::now() + Duration::from_secs(4);
        let mut applied_ok = false;
        let mut post_abr_video_frames = 0usize;
        while Instant::now() < bitrate_deadline && (!applied_ok || post_abr_video_frames < 5) {
            if let Ok(frame) =
                tokio::time::timeout(Duration::from_millis(30), hmd.recv_mux()).await
                && frame.channel == 5
            {
                let (hdr, _bs) =
                    split_video_frame_payload(&frame.payload).expect("解析桌面视频帧头失败");
                if let Some(prev) = last_video_fidx {
                    assert_eq!(
                        hdr.frame_index,
                        prev + 1,
                        "桌面 4K60 视频推流不得重置 frame_index"
                    );
                }
                last_video_fidx = Some(hdr.frame_index);
                post_abr_video_frames += 1;
            }
            let (q_tx, q_rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryDesktopWorkerBitrates(q_tx))
                .await
                .unwrap();
            let bitrates = q_rx.await.unwrap();
            if bitrates.get("pico_phys_0").copied() == Some(81_920) {
                applied_ok = true;
            }
        }
        assert!(
            applied_ok,
            "真实 GPU 4K60 DesktopWirelessWorker 在桌面态必须保持原生 81,920 kbps 码率不被误降速"
        );
        assert!(
            post_abr_video_frames >= 5,
            "ABR 调码率后 4K60 视频推流必须保持连续递增 frame_index"
        );

        // 4) 桌面态触发 EmitAutoRatePanelNow：验证仅按桌面 ceiling_kbps (81,920) 刷新本地遥测 qosRatio (45000 / 81920)，
        //    绝不向 ControlTrack Ch 0x06 发送 ChangeConfigEvent(autoRatePanel)，且 GUI IPC 快照同时保留 ABR + Wi-Fi 遥测
        agent
            .control_tx
            .send(RuntimeControlCommand::EmitAutoRatePanelNow)
            .await
            .unwrap();
        let quiet_deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < quiet_deadline {
            if let Ok(frame) =
                tokio::time::timeout(Duration::from_millis(25), hmd.recv_mux()).await
            {
                if frame.channel == 5 {
                    let (hdr, _) = split_video_frame_payload(&frame.payload).unwrap();
                    if let Some(prev) = last_video_fidx {
                        assert_eq!(hdr.frame_index, prev + 1);
                    }
                    last_video_fidx = Some(hdr.frame_index);
                } else if frame.channel == 6
                    && let Ok(SessionControlEvent::ChangeConfig(cfg_ev)) =
                        decode_session_control_event(&frame.payload)
                {
                    assert!(
                        !cfg_ev.config_json_string.contains("autoRatePanel"),
                        "Desktop 4K60 mode MUST NOT emit ChangeConfigEvent(autoRatePanel) on Ch 0x06"
                    );
                }
            }
        }

        // 再次注入新的 DesktopStreamingHmdEvent，验证更新 Wi-Fi 遥测绝不覆盖已生效 ABR 状态
        hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DesktopStreamingHmd(
            DesktopStreamingHmdEvent {
                wireless_channel: "37".to_owned(),
                wireless_rssi: "-62".to_owned(),
                wireless_speed: "2402".to_owned(),
                wireless_frequency: "6135".to_owned(),
                usb_type: "USB 3.2".to_owned(),
                usb_speed: "5000".to_owned(),
                display_names: vec!["DP-2".to_owned()],
                display_id: vec!["pico_phys_0".to_owned()],
            },
        )))
        .await;

        let mut joint_snap_ok = false;
        let snap_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < snap_deadline {
            let _ = tokio::time::timeout(Duration::from_millis(20), hmd.recv_mux()).await;
            let snap = fetch_fresh_gui_snapshot(&gui_sock).await;
            let st = &snap.streaming_telemetry;
            if st.wifi_band.as_deref() == Some("6 GHz")
                && st.wifi_channel.as_deref() == Some("37")
                && st.wifi_link_speed.as_deref() == Some("2402 Mbps")
                && st.wifi_rssi_dbm == Some(-62)
                && st.wired_bandwidth.as_deref() == Some("USB 3.2 · 5 Gbps")
                && st.visible_width == 3840
                && st.visible_height == 2160
                && st.coded_height == 2176
                && st.target_fps == 60
                && st.hmd_reported_fps == 60
                && !st.abr_active
                && st.target_bitrate_kbps == 81_920
                && st.abr_ceiling_bitrate_kbps == 81_920
                && (st.abr_qos_ratio - (45_000.0 / 81_920.0)).abs() < 1e-6
            {
                joint_snap_ok = true;
                break;
            }
        }
        assert!(
            joint_snap_ok,
            "GUI IPC StreamingTelemetryView 必须同时完整保留 4K60、ABR 与最新 Wi-Fi/有线链路遥测"
        );

        // 5) 开启慢释放（140ms > flush_and_close 100ms），执行优雅停服并核验：
        //    退休 4K60 工作线程完全退出、音频后端停流、且对端在干净 TCP EOF 前完整收到 DisconnectRequest 尾包
        slow_drop_flag.store(true, Ordering::Release);
        let mut peer_stream = hmd.stream;
        let mut peer_buf = hmd.rx_buf;
        let dropped_for_reader = Arc::clone(&provider_dropped_flag);
        let peer_reader = tokio::spawn(async move {
            let mut saw_disconnect = false;
            loop {
                while let Some(mux) =
                    try_decode_mux_frame(&mut peer_buf).expect("停服尾包 mux 解码失败")
                {
                    if mux.channel == CHANNEL_DEFAULT_PICO_CONNECT
                        && let Ok(Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(_))) =
                            decode_ch1_event(&mux.payload)
                    {
                        saw_disconnect = true;
                    }
                }
                let mut tmp = [0u8; 16384];
                let n = peer_stream.read(&mut tmp).await.expect("读取停服尾包失败");
                if n == 0 {
                    break;
                }
                peer_buf.extend_from_slice(&tmp[..n]);
            }
            let saw_provider_dropped_at_eof = dropped_for_reader.load(Ordering::Acquire);
            (saw_disconnect, saw_provider_dropped_at_eof, peer_buf.is_empty())
        });

        agent.shutdown().await;

        let (saw_disconnect, saw_provider_dropped_at_eof, clean_frame_boundary) =
            tokio::time::timeout(Duration::from_secs(5), peer_reader)
                .await
                .expect("优雅停服后对端应在超时内收到干净 TCP EOF")
                .expect("peer_reader 任务异常退出");
        assert!(
            saw_provider_dropped_at_eof,
            "优雅停服必须先 drain_retiring_workers 等 4K60 编码工作线程彻底退出再关闭 TCP"
        );
        assert!(
            saw_disconnect,
            "优雅停服后对端必须在干净 EOF 前完整收到 DisconnectRequest 尾包"
        );
        assert!(clean_frame_boundary, "停服尾包流边界必须完整");
        assert!(
            audio_state.lock().unwrap().stop_calls >= 1,
            "优雅停服必须调用音频后端 stop_streams 回收双向 PipeWire 资源"
        );
    });
}
