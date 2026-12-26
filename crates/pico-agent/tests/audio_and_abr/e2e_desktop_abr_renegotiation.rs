use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use pico_agent::abr::AbrSignalSample;
use pico_agent::audio::DownlinkCaptureMode;
use pico_agent::capabilities::PhysicalDisplayInfo;
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};

use crate::in_memory_vdisp::InMemoryVirtualOutputProvider;
use pico_ipc::control::{
    AudioOutputMode, ControlCommand, DesktopPortalCapabilities, HostCapabilities,
    StreamingSettings, VideoAndMemoryCapabilities, VideoCodecCapability, VideoEncoderBackendKind,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event, encode_ch1_mux_frame};
use pico_protocol::config::{HostConnectPolicy, VerificationMode};
use pico_protocol::frame::CHANNEL_DEFAULT_PICO_CONNECT;
use pico_protocol::messages::{
    AddVirtualDisplayRequest, AudioCodecParam, AudioTrack, ChangeDisplayStreamingParamRequest,
    CloseDisplayRequest, ConnectionType, ControlTrack, DEFAULT_SESSION_NAME,
    DEFAULT_STREAM_FRAMING_MODE, DisplayResolution, DisplayStreamingParam, SessionActionType,
    SessionParam, SetStreamingSessionParamResponse, StartDisplayStreamingRequest,
    StreamFramingParam, TrackDirection, TransportParam, VideoTrack,
};
use tokio::io::AsyncWriteExt;
use tokio::sync::oneshot;

use super::harness::*;

#[tokio::test]
async fn e2e_desktop_abr_preserves_target_across_renegotiation_resize_and_partial_virtual_display_close()
 {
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
    cfg.shm_name = "pico-desktop-abr-r1-e2e".to_owned();

    let runtime = start_agent_runtime(cfg).await.unwrap();
    let (mut tcp, mut rx_buf) = handshake_and_authorize_mock_headset(runtime.main_tcp_addr).await;

    // 开启自动码率 + 仅头戴发声，同时检验桌面重协商期间不重建 Hmd 虚拟 Sink
    let settings = StreamingSettings {
        game_auto_bitrate: true,
        audio_output: AudioOutputMode::Hmd,
        ..StreamingSettings::default()
    };
    send_gui_command(
        &runtime_paths.gui_socket(),
        ControlCommand::UpdateStreamingSettings(settings),
    )
    .await;

    // 1) 创建 1 块虚拟屏并与主物理屏组成双屏桌面串流（总上限 = 40_000 + 40_000 = 80_000 kbps）
    let add_vdisp = Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayRequest(
        AddVirtualDisplayRequest {
            request_id: "reqAddV01".to_owned(),
            frame_rate: 60,
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &add_vdisp).unwrap())
        .await
        .unwrap();
    let vdisp_id = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(resp))) =
                decode_ch1_event(&frame.payload)
        {
            break resp.display_info.unwrap().display_id;
        }
    };

    let start_req = Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingRequest(
        StartDisplayStreamingRequest {
            request_id: "reqDeskAbr01".to_owned(),
            streaming_params: vec![
                DisplayStreamingParam {
                    display_id: "disp_1".to_owned(),
                    resolution: Some(DisplayResolution {
                        width: 1920.0,
                        height: 1080.0,
                        scale: 1.0,
                    }),
                    frame_rate: 60,
                    bitrate_kbps: 40_000,
                    ..Default::default()
                },
                DisplayStreamingParam {
                    display_id: vdisp_id.clone(),
                    resolution: Some(DisplayResolution {
                        width: 1920.0,
                        height: 1080.0,
                        scale: 1.0,
                    }),
                    frame_rate: 60,
                    bitrate_kbps: 40_000,
                    ..Default::default()
                },
            ],
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &start_req).unwrap())
        .await
        .unwrap();

    let sess_req = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req))) =
                decode_ch1_event(&frame.payload)
            && req.action_type == SessionActionType::Desktop.as_i32()
        {
            break *req;
        }
    };
    let sp = sess_req.session_param.unwrap();
    let make_desktop_resp = |req_id: String, sp_in: &SessionParam| {
        let video_tracks = sp_in
            .video_tracks
            .iter()
            .enumerate()
            .map(|(i, vt)| VideoTrack {
                track_id: vt.track_id.clone(),
                display_or_eye_name: vt.display_or_eye_name.clone(),
                codec_param: None,
                transport: Some(TransportParam {
                    connection_type: ConnectionType::Tcp.as_i32(),
                    direction: TrackDirection::Recv.as_i32(),
                    channel_id: if i == 0 { 5 } else { 7 + (i as u32 - 1) },
                }),
                framing: None,
                src_width: vt.src_width,
                src_height: vt.src_height,
                display_width: vt.display_width,
                display_height: vt.display_height,
            })
            .collect();
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: req_id,
                action_type: SessionActionType::Desktop.as_i32(),
                session_param: Some(SessionParam {
                    session_id: sp_in.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: vec![AudioTrack {
                        track_id: sp_in.audio_tracks[0].track_id.clone(),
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
                    video_tracks,
                    control_track: Some(ControlTrack {
                        track_id: sp_in.control_track.as_ref().unwrap().track_id.clone(),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Duplex.as_i32(),
                            channel_id: 6,
                        }),
                    }),
                    udp_probe: None,
                }),
            },
        )))
    };

    let init_resp = make_desktop_resp(sess_req.request_id.clone(), &sp);
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &init_resp).unwrap())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let initial_view = runtime.state_rx.borrow().clone();
    assert_eq!(initial_view.streaming_telemetry.active_video_tracks, 2);
    assert_eq!(
        initial_view.streaming_telemetry.abr_ceiling_bitrate_kbps,
        80_000
    );
    let downlink_configures_before_reneg = {
        let st = audio_state.lock().unwrap();
        assert_eq!(
            st.downlink_modes.last().copied(),
            Some(DownlinkCaptureMode::IsolatedVirtualSink)
        );
        assert_eq!(
            st.downlink_modes
                .iter()
                .filter(|m| **m == DownlinkCaptureMode::IsolatedVirtualSink)
                .count(),
            1
        );
        st.downlink_modes.len()
    };

    // 2) L3：桌面模式固定关闭 ABR，即使注入 8% 丢包也保持原上限 80_000 kbps（每屏 40_000 kbps）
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
    assert_eq!(dec.target_bitrate_kbps, 80_000);

    // 查询实际运行的桌面编码器工作线程（有可用 Vulkan Video 时校验真实编码器码率同步）
    async fn query_worker_bitrates(
        control_tx: &tokio::sync::mpsc::Sender<RuntimeControlCommand>,
    ) -> std::collections::BTreeMap<String, u32> {
        let (tx, rx) = oneshot::channel();
        control_tx
            .send(RuntimeControlCommand::QueryDesktopWorkerBitrates(tx))
            .await
            .unwrap();
        rx.await.unwrap()
    }
    async fn wait_worker_bitrate(
        control_tx: &tokio::sync::mpsc::Sender<RuntimeControlCommand>,
        display_id: &str,
        expected: u32,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let map = query_worker_bitrates(control_tx).await;
            if map.get(display_id).copied() == Some(expected) {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "expected desktop worker {display_id} applied bitrate {expected}, got {:?}",
                    map
                );
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    let workers_after_abr = query_worker_bitrates(&runtime.control_tx).await;
    assert!(
        workers_after_abr.is_empty() || workers_after_abr.len() == 2,
        "expected either 0 (headless) or 2 active desktop workers, got {:?}",
        workers_after_abr
    );
    let has_gpu_workers = !workers_after_abr.is_empty();
    if has_gpu_workers {
        wait_worker_bitrate(&runtime.control_tx, "disp_1", 40_000).await;
        wait_worker_bitrate(&runtime.control_tx, &vdisp_id, 40_000).await;
    }

    // 3) 路径 A（start_or_update_desktop_workers）：再次收到 SetStreamingSessionParamResponse(Desktop)
    //    必须保持桌面原生上限（每屏 40_000 kbps，ABR 仍禁用），且不销毁重建 Hmd 下行音频流。
    let reneg_resp = make_desktop_resp("reqReneg01".to_owned(), &sp);
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &reneg_resp).unwrap())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    {
        let st = audio_state.lock().unwrap();
        assert_eq!(
            st.downlink_modes.len(),
            downlink_configures_before_reneg,
            "Desktop renegotiation must not recreate PipeWire Hmd virtual sink"
        );
        assert!(st.active_downlink_tx.is_some());
    }
    let after_reneg_view = runtime.state_rx.borrow().clone();
    assert!(!after_reneg_view.streaming_telemetry.abr_active);
    assert_eq!(
        after_reneg_view.streaming_telemetry.target_bitrate_kbps,
        80_000
    );
    if has_gpu_workers {
        wait_worker_bitrate(&runtime.control_tx, "disp_1", 40_000).await;
        wait_worker_bitrate(&runtime.control_tx, &vdisp_id, 40_000).await;
    }

    // 4) 路径 B（handle_change_display_streaming_param_request）：修改主屏分辨率/码率至 60_000 kbps
    //    桌面模式禁用 ABR，总目标同步升至 100_000 kbps（主屏 60_000 kbps、虚拟屏 40_000 kbps）。
    let change_req = Ch1EventEnvelope::Auth(AuthCh1Event::ChangeDisplayStreamingParamRequest(
        ChangeDisplayStreamingParamRequest {
            request_id: "reqChgParam01".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "disp_1".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 2560.0,
                    height: 1440.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 60_000,
                ..Default::default()
            }],
        },
    ));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &change_req).unwrap())
        .await
        .unwrap();
    let chg_sess_req = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req))) =
                decode_ch1_event(&frame.payload)
            && req.action_type == SessionActionType::Desktop.as_i32()
        {
            break *req;
        }
    };
    tokio::time::sleep(Duration::from_millis(60)).await;

    let after_change_view = runtime.state_rx.borrow().clone();
    assert!(!after_change_view.streaming_telemetry.abr_active);
    assert_eq!(
        after_change_view
            .streaming_telemetry
            .abr_ceiling_bitrate_kbps,
        100_000
    );
    assert_eq!(
        after_change_view.streaming_telemetry.target_bitrate_kbps,
        100_000
    );
    if has_gpu_workers {
        wait_worker_bitrate(&runtime.control_tx, "disp_1", 60_000).await;
        wait_worker_bitrate(&runtime.control_tx, &vdisp_id, 40_000).await;
    }
    // 回发对应 SetStreamingSessionParamResponse，进一步验证重协商后仍保持 60_000 / 40_000
    let chg_sp = chg_sess_req.session_param.unwrap();
    let chg_resp = make_desktop_resp(chg_sess_req.request_id, &chg_sp);
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &chg_resp).unwrap())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    if has_gpu_workers {
        wait_worker_bitrate(&runtime.control_tx, "disp_1", 60_000).await;
        wait_worker_bitrate(&runtime.control_tx, &vdisp_id, 40_000).await;
    }

    // 5) 路径 C（handle_closed_displays_stream_cleanup）：关闭虚拟屏，仅保留 disp_1（60_000 kbps）
    //    总上限与目标码率同步收敛为 60_000 kbps，ABR 保持禁用。
    let close_req =
        Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(CloseDisplayRequest {
            request_id: "reqCloseV01".to_owned(),
            display_id: vec![vdisp_id.clone()],
        }));
    tcp.write_all(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, &close_req).unwrap())
        .await
        .unwrap();
    let _close_reneg = loop {
        let frame = read_mux_frame(&mut tcp, &mut rx_buf, Duration::from_secs(3)).await;
        if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT
            && let Ok(Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req))) =
                decode_ch1_event(&frame.payload)
            && req.action_type == SessionActionType::Desktop.as_i32()
        {
            break *req;
        }
    };
    tokio::time::sleep(Duration::from_millis(60)).await;

    let after_close_view = runtime.state_rx.borrow().clone();
    assert_eq!(after_close_view.streaming_telemetry.active_video_tracks, 1);
    assert_eq!(
        after_close_view
            .streaming_telemetry
            .abr_ceiling_bitrate_kbps,
        60_000
    );
    assert_eq!(
        after_close_view.streaming_telemetry.target_bitrate_kbps,
        60_000
    );
    assert!(!after_close_view.streaming_telemetry.abr_active);
    if has_gpu_workers {
        wait_worker_bitrate(&runtime.control_tx, "disp_1", 60_000).await;
        let final_workers = query_worker_bitrates(&runtime.control_tx).await;
        assert!(!final_workers.contains_key(&vdisp_id));
    }

    runtime.shutdown().await;
}
