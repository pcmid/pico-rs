use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use pico_agent::abr::AbrSignalSample;
use pico_agent::audio::{AUDIO_PCM_10MS_BYTES, DownlinkCaptureMode};
use pico_agent::capabilities::PhysicalDisplayInfo;
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};

use crate::in_memory_vdisp::InMemoryVirtualOutputProvider;
use pico_ipc::control::{
    ActiveStreamingMode, AudioOutputMode, ControlCommand, DesktopPortalCapabilities,
    HostCapabilities, StreamingSettings, VideoAndMemoryCapabilities, VideoCodecCapability,
    VideoEncoderBackendKind,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event, encode_ch1_mux_frame};
use pico_protocol::config::{HostConnectPolicy, VerificationMode};
use pico_protocol::frame::CHANNEL_DEFAULT_PICO_CONNECT;
use pico_protocol::messages::{
    AudioCodecParam, AudioTrack, ConnectionType, ControlTrack, DEFAULT_SESSION_NAME,
    DEFAULT_STREAM_FRAMING_MODE, DisplayResolution, DisplayStreamingParam, LaunchSteamVrRequest,
    SessionActionType, SessionParam, SetStreamingSessionParamResponse,
    StartDisplayStreamingRequest, StartSteamVrStreamingRequest, StreamFramingParam, TrackDirection,
    TransportParam, UpdateDesktopStreamingStatisticsEvent, VR_EYE_TRACK_LEFT, VR_EYE_TRACK_RIGHT,
    VideoCodecKind, VideoCodecParam, VideoTrack,
};
use pico_protocol::tracking::{SessionControlEvent, decode_session_control_event};
use tokio::io::AsyncWriteExt;
use tokio::sync::oneshot;

use super::harness::*;

// =============================================================================
// 3. 端到端集成测试：Mock 头显 TCP 双向 Ch 0x03 音频收发 + ABR autoRatePanel & Telemetry
// =============================================================================

#[tokio::test]
async fn e2e_bidirectional_ch03_audio_and_abr_autoratepanel_and_telemetry() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("run"));
    let cfg_path = tmp.path().join("config.json");

    let audio_backend = RecordingAudioBackend::default();
    let audio_state = Arc::clone(&audio_backend.state);

    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.config_file_path = Some(cfg_path);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: false,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.async_capability_probe = false;
    cfg.host_capabilities_override = Some(HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            vulkan_external_memory_dma_buf: true,
            vulkan_external_memory_opaque_fd: true,
            vulkan_external_semaphore_fd: true,
        },
        desktop_portal: DesktopPortalCapabilities {
            pipewire_audio: true,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    });
    cfg.desktop_frame_provider_factory = Some(Arc::new(|_gpu, _w, _h| {
        Ok(Box::new(TestPatternFrameProvider::new()))
    }));
    cfg.virtual_display_provider = Some(Arc::new(InMemoryVirtualOutputProvider::new()));
    cfg.gui_launch_spec = GuiLaunchSpec::disabled();
    cfg.ch0_keepalive_interval = Duration::from_secs(60);
    cfg.swapchain_alloc_mode = SwapchainAllocMode::default();
    cfg.frame_consume_mode = FrameConsumeMode::Immediate;
    cfg.clipboard_backend = Some(Box::new(NullClipboard));
    cfg.audio_backend = Some(Box::new(audio_backend));
    cfg.tray_backend = Some(Box::new(NullTray));
    cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo {
        display_id: "disp_1".to_owned(),
        connector_name: "MOCK-1".to_owned(),
        display_name: "Mock Primary Display".to_owned(),
        native_width: 1920,
        native_height: 1080,
        logical_width: 1920,
        logical_height: 1080,
        stream_width: 1920,
        stream_height: 1080,
        refresh_hz: 60,
        origin_x: 0,
        origin_y: 0,
        rotation_clockwise_degree: 0,
        main_display: true,
        modes: Vec::new(),
    }]);
    cfg.shm_name = "pico-audio-abr-e2e".to_owned();

    let runtime = start_agent_runtime(cfg).await.unwrap();
    let (mut tcp, mut rx_buf) = handshake_and_authorize_mock_headset(runtime.main_tcp_addr).await;

    // 1) 头显发起桌面串流并协商音频下行通道 ch=0x03、控制通道 ch=0x06
    let start_desktop = Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingRequest(
        StartDisplayStreamingRequest {
            request_id: "reqDsk01".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "disp_1".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 40_000,
                ..Default::default()
            }],
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &start_desktop).unwrap())
        .await
        .unwrap();

    let session_req = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req))) =
                decode_ch1_event(&frame.payload)
        {
            break *req;
        }
    };
    let req_sp = session_req.session_param.unwrap();
    let speaker_tid = req_sp.audio_tracks[0].track_id.clone();
    let mic_tid = req_sp.audio_tracks[1].track_id.clone();
    let ctrl_tid = req_sp.control_track.as_ref().unwrap().track_id.clone();
    let vid_tid = req_sp.video_tracks[0].track_id.clone();

    let hmd_resp = Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamResponse(
        Box::new(SetStreamingSessionParamResponse {
            request_id: session_req.request_id,
            action_type: SessionActionType::Desktop.as_i32(),
            session_param: Some(SessionParam {
                session_id: req_sp.session_id.clone(),
                session_name: DEFAULT_SESSION_NAME.to_owned(),
                audio_tracks: vec![
                    AudioTrack {
                        track_id: speaker_tid,
                        codec_param: Some(AudioCodecParam::default_pcm_48k_stereo()),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 3, // 头显协商下行音频通道 Ch 0x03
                        }),
                        framing: Some(StreamFramingParam {
                            mode: DEFAULT_STREAM_FRAMING_MODE,
                        }),
                    },
                    AudioTrack {
                        track_id: mic_tid,
                        codec_param: Some(AudioCodecParam::default_pcm_48k_stereo()),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Send.as_i32(),
                            channel_id: 4,
                        }),
                        framing: Some(StreamFramingParam {
                            mode: DEFAULT_STREAM_FRAMING_MODE,
                        }),
                    },
                ],
                video_tracks: vec![VideoTrack {
                    track_id: vid_tid,
                    display_or_eye_name: "disp_1".to_owned(),
                    codec_param: Some(VideoCodecParam {
                        codec: VideoCodecKind::Hevc.as_i32(),
                        coded_width: 1920,
                        coded_height: 1088,
                        bitrate_kbps: 40_000,
                        frame_rate: 60,
                        ..Default::default()
                    }),
                    transport: Some(TransportParam {
                        connection_type: ConnectionType::Tcp.as_i32(),
                        direction: TrackDirection::Recv.as_i32(),
                        channel_id: 5,
                    }),
                    framing: Some(StreamFramingParam {
                        mode: DEFAULT_STREAM_FRAMING_MODE,
                    }),
                    src_width: 1920,
                    src_height: 1080,
                    display_width: 1920,
                    display_height: 1080,
                }],
                control_track: Some(ControlTrack {
                    track_id: ctrl_tid,
                    transport: Some(TransportParam {
                        connection_type: ConnectionType::Tcp.as_i32(),
                        direction: TrackDirection::Duplex.as_i32(),
                        channel_id: 6, // 头显协商 ControlTrack Ch 0x06
                    }),
                }),
                udp_probe: None,
            }),
        }),
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &hmd_resp).unwrap())
        .await
        .unwrap();

    // 等待后端绑定音频下行通道并拉起 PipeWire 采集/虚拟麦克风
    tokio::time::sleep(Duration::from_millis(80)).await;
    {
        let st = audio_state.lock().unwrap();
        assert_eq!(
            st.downlink_modes.last().copied(),
            Some(DownlinkCaptureMode::MonitorDefaultSink)
        );
        assert_eq!(st.virtual_mic_configs.last().copied(), Some((true, false)));
    }

    // 2) 下行音频：推入非对齐两段（2,500 B + 1,340 B = 3,840 B），验证头显在 Ch 0x03 收到精确 2 帧 1,920 B 裸 PCM
    let full_downlink = make_tone_pcm(AUDIO_PCM_10MS_BYTES * 2, 2_400);
    let (r1_tx, r1_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: full_downlink[..2_500].to_vec(),
            reply: r1_tx,
        })
        .await
        .unwrap();
    assert_eq!(r1_rx.await.unwrap(), 1);

    let (r2_tx, r2_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: full_downlink[2_500..].to_vec(),
            reply: r2_tx,
        })
        .await
        .unwrap();
    assert_eq!(r2_rx.await.unwrap(), 1);

    let mut received_audio = Vec::new();
    while received_audio.len() < 2 {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == 0x03 {
            assert_eq!(frame.payload.len(), AUDIO_PCM_10MS_BYTES);
            received_audio.push(frame.payload.to_vec());
        }
    }
    assert_eq!(received_audio[0], &full_downlink[..AUDIO_PCM_10MS_BYTES]);
    assert_eq!(received_audio[1], &full_downlink[AUDIO_PCM_10MS_BYTES..]);

    // 3) 经 GUI IPC 切为「仅电脑发声」+ 100% 麦克风音量，验证下行立即停发，上行麦克风按 2.0x 饱和增益写入虚拟麦克风
    let mut settings = StreamingSettings {
        audio_output: AudioOutputMode::Pc,
        audio_mic_enabled: true,
        audio_mic_volume_pct: 100,
        ..StreamingSettings::default()
    };
    send_gui_command(
        &runtime_paths.gui_socket(),
        ControlCommand::UpdateStreamingSettings(settings.clone()),
    )
    .await;

    let (r3_tx, r3_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: full_downlink.clone(),
            reply: r3_tx,
        })
        .await
        .unwrap();
    assert_eq!(r3_rx.await.unwrap(), 0);
    assert_eq!(
        audio_state.lock().unwrap().downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::Disabled)
    );

    // 头显发送 1,920 B 麦克风 PCM 到 Ch 0x03（M5：100% 音量由头显端生效，PC 侧位级无损透传，绝不 2.0x 削波）
    let hmd_mic_pcm = make_tone_pcm(AUDIO_PCM_10MS_BYTES, 20_000);
    send_mux_frame(&mut tcp, 0x03, &hmd_mic_pcm).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    {
        let st = audio_state.lock().unwrap();
        assert_eq!(st.virtual_mic_frames.len(), 1);
        assert_eq!(st.virtual_mic_frames[0].len(), AUDIO_PCM_10MS_BYTES);
        assert!(
            read_i16_samples(&st.virtual_mic_frames[0])
                .iter()
                .all(|&s| s == 20_000)
        );
    }

    // 4) L3：验证桌面模式下即使 game_auto_bitrate=true，ABR 也固定禁用（对齐官方 AbrSessionRuntime），
    //    不降桌面码率且绝不向 ControlTrack 发送 autoRatePanel，仅上报桌面 qosRatio 遥测。
    let stat_ev = Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDesktopStreamingStatistics(
        UpdateDesktopStreamingStatisticsEvent {
            total_rx_bitrate_kbps: 30_000,
            fps: 60,
            ..Default::default()
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &stat_ev).unwrap())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 注入重度丢包：桌面模式下 ABR 必须保持禁用，码率维持原上限 40_000 kbps
    let (abr_tx, abr_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::EvaluateAbrSample {
            sample: AbrSignalSample {
                now_ms: 10_000,
                rtt_us: Some(6_000),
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
    let dec = abr_rx.await.unwrap();
    assert!(!dec.active, "Desktop mode must keep ABR disabled");
    assert_eq!(dec.target_bitrate_kbps, 40_000);

    // 核验 StreamingTelemetryView 实时同步
    let view = runtime.state_rx.borrow().clone();
    assert!(!view.streaming_telemetry.abr_active);
    assert_eq!(view.streaming_telemetry.target_bitrate_kbps, 40_000);
    assert_eq!(view.streaming_telemetry.abr_ceiling_bitrate_kbps, 40_000);

    // 桌面模式下触发 EmitAutoRatePanelNow：仅按桌面 kbps 上限更新本地 StreamingTelemetryView，
    // 绝不向 ControlTrack Ch 0x06 发送 ChangeConfigEvent(autoRatePanel)（头显桌面模式会报 undefined event）。
    runtime
        .control_tx
        .send(RuntimeControlCommand::EmitAutoRatePanelNow)
        .await
        .unwrap();
    let (desk_bar_tx, desk_bar_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::QueryDesktopWorkerBitrates(
            desk_bar_tx,
        ))
        .await
        .unwrap();
    let _ = desk_bar_rx.await.unwrap();

    let desk_panel_view = runtime.state_rx.borrow().clone();
    assert!(!desk_panel_view.streaming_telemetry.abr_active);
    assert_eq!(
        desk_panel_view.streaming_telemetry.target_bitrate_kbps,
        40_000
    );
    assert!(
        (desk_panel_view.streaming_telemetry.abr_qos_ratio - 0.75).abs() < 1e-6,
        "desktop qosRatio must divide by desktop ceiling_kbps (30000 / 40000 = 0.75), got {}",
        desk_panel_view.streaming_telemetry.abr_qos_ratio
    );
    let desk_ctrl_wait = tokio::time::timeout(Duration::from_millis(120), async {
        loop {
            let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(1)).await;
            if frame.channel == 6
                && let Ok(SessionControlEvent::ChangeConfig(cfg_ev)) =
                    decode_session_control_event(&frame.payload)
                && cfg_ev.config_json_string.contains("autoRatePanel")
            {
                return true;
            }
        }
    })
    .await;
    assert!(
        desk_ctrl_wait.is_err(),
        "Desktop mode MUST NOT emit ChangeConfigEvent(autoRatePanel) on ControlTrack"
    );

    // 5) 串流中途关闭「自动码率」开关，验证立即恢复上限且本地遥测 abr_active 归 false
    settings.game_auto_bitrate = false;
    send_gui_command(
        &runtime_paths.gui_socket(),
        ControlCommand::UpdateStreamingSettings(settings.clone()),
    )
    .await;
    let restored_view = runtime.state_rx.borrow().clone();
    assert!(!restored_view.streaming_telemetry.abr_active);
    assert_eq!(
        restored_view.streaming_telemetry.target_bitrate_kbps,
        40_000
    );

    runtime
        .control_tx
        .send(RuntimeControlCommand::EmitAutoRatePanelNow)
        .await
        .unwrap();
    let (desk_off_tx, desk_off_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::QueryDesktopWorkerBitrates(
            desk_off_tx,
        ))
        .await
        .unwrap();
    let _ = desk_off_rx.await.unwrap();
    assert!(!runtime.state_rx.borrow().streaming_telemetry.abr_active);

    // 6) 切换至 VR 串流并开启 ABR，验证 VR 模式同样具备 ABR 降码率与动态码率上限变更
    settings.game_auto_bitrate = true;
    settings.audio_output = AudioOutputMode::Hmd;
    send_gui_command(
        &runtime_paths.gui_socket(),
        ControlCommand::UpdateStreamingSettings(settings),
    )
    .await;

    let launch_vr =
        Ch1EventEnvelope::Auth(AuthCh1Event::LaunchSteamVrRequest(LaunchSteamVrRequest {
            request_id: "reqVrLaunch001".to_owned(),
        }));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &launch_vr).unwrap())
        .await
        .unwrap();
    let start_vr = Ch1EventEnvelope::Auth(AuthCh1Event::StartSteamVrStreamingRequest(
        StartSteamVrStreamingRequest {
            request_id: "reqVr001".to_owned(),
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &start_vr).unwrap())
        .await
        .unwrap();
    let vr_req = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req))) =
                decode_ch1_event(&frame.payload)
            && req.action_type == SessionActionType::SteamVr.as_i32()
        {
            break *req;
        }
    };
    let vr_sp = vr_req.session_param.unwrap();
    let vr_resp = Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
        SetStreamingSessionParamResponse {
            request_id: vr_req.request_id,
            action_type: SessionActionType::SteamVr.as_i32(),
            session_param: Some(SessionParam {
                session_id: vr_sp.session_id,
                session_name: DEFAULT_SESSION_NAME.to_owned(),
                audio_tracks: vec![AudioTrack {
                    track_id: vr_sp.audio_tracks[0].track_id.clone(),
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
                video_tracks: vec![
                    VideoTrack {
                        track_id: vr_sp.video_tracks[0].track_id.clone(),
                        display_or_eye_name: VR_EYE_TRACK_LEFT.to_owned(),
                        codec_param: None,
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 5,
                        }),
                        framing: None,
                        src_width: 1920,
                        src_height: 1920,
                        display_width: 1920,
                        display_height: 1920,
                    },
                    VideoTrack {
                        track_id: vr_sp.video_tracks[1].track_id.clone(),
                        display_or_eye_name: VR_EYE_TRACK_RIGHT.to_owned(),
                        codec_param: None,
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Recv.as_i32(),
                            channel_id: 7,
                        }),
                        framing: None,
                        src_width: 1920,
                        src_height: 1920,
                        display_width: 1920,
                        display_height: 1920,
                    },
                ],
                control_track: Some(ControlTrack {
                    track_id: vr_sp.control_track.as_ref().unwrap().track_id.clone(),
                    transport: Some(TransportParam {
                        connection_type: ConnectionType::Tcp.as_i32(),
                        direction: TrackDirection::Duplex.as_i32(),
                        channel_id: 6,
                    }),
                }),
                udp_probe: None,
            }),
        },
    )));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &vr_resp).unwrap())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    assert_eq!(
        audio_state.lock().unwrap().downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::IsolatedVirtualSink)
    );
    let vr_view_before = runtime.state_rx.borrow().clone();
    assert_eq!(
        vr_view_before.streaming_telemetry.mode,
        ActiveStreamingMode::VrStereo
    );
    let vr_ceiling = vr_view_before.streaming_telemetry.abr_ceiling_bitrate_kbps;
    assert_eq!(vr_ceiling, 61_440);

    // VR 弱网发送队列丢帧背压触发降码率
    let (vr_abr_tx, vr_abr_rx) = oneshot::channel();
    runtime
        .control_tx
        .send(RuntimeControlCommand::EvaluateAbrSample {
            sample: AbrSignalSample {
                now_ms: 20_000,
                rtt_us: Some(5_000),
                window_loss_ratio: 0.0,
                queue_depth: 420,
                queue_capacity: 512,
                queue_dropped_delta: 3,
                queue_wait_ms: 50,
            },
            reply: vr_abr_tx,
        })
        .await
        .unwrap();
    let vr_dec = vr_abr_rx.await.unwrap();
    assert!(vr_dec.active);
    assert!(vr_dec.changed);
    assert!(vr_dec.target_bitrate_kbps < vr_ceiling);

    // L3：VR 模式下 ABR 改变目标码率后立即主动向 ControlTrack Ch 0x06 推送 autoRatePanel（无需等待 1Hz 定时）
    let vr_panel_json = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == 6
            && let Ok(SessionControlEvent::ChangeConfig(cfg_ev)) =
                decode_session_control_event(&frame.payload)
        {
            let v: serde_json::Value = serde_json::from_str(&cfg_ev.config_json_string).unwrap();
            if v.get("autoRatePanel").is_some() {
                break v;
            }
        }
    };
    assert_eq!(vr_panel_json["autoRatePanel"]["active"], true);
    assert_eq!(
        vr_panel_json["autoRatePanel"]["targetKbps"],
        vr_dec.target_bitrate_kbps
    );
    assert!(
        (vr_panel_json["autoRatePanel"]["qosRatio"].as_f64().unwrap() - 0.5).abs() < 1e-6,
        "expected VR qosRatio = 30000 / 60000 = 0.5, got {}",
        vr_panel_json["autoRatePanel"]["qosRatio"]
    );

    // 优雅停服并验证全部音频资源自动销毁清理
    runtime.shutdown().await;
    let final_audio = audio_state.lock().unwrap();
    assert_eq!(
        final_audio.downlink_modes.last().copied(),
        Some(DownlinkCaptureMode::Disabled)
    );
    assert_eq!(
        final_audio.virtual_mic_configs.last().copied(),
        Some((false, true))
    );
    assert!(final_audio.stop_streams_calls >= 1);
}
