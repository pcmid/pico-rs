use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ash::vk;
use pico_agent::capabilities::{
    PHYSICAL_DESKTOP_MAX_STREAM_FPS, PhysicalDisplayInfo, PhysicalDisplayMode,
    VIRTUAL_DESKTOP_MAX_STREAM_FPS, clamp_desktop_stream_fps,
};
use pico_agent::connection_slot::parse_hmd_link_telemetry;
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::desktop_capture::{CapturedDesktopFrame, CapturedFrameBacking, DesktopCaptureTier};
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::runtime::{AgentRuntimeConfig, start_agent_runtime};
use pico_agent::wireless_stream::DesktopFrameProvider;
use pico_ipc::control::{
    ActiveStreamingMode, HostCapabilities, VideoCodecCapability, VideoEncoderBackendKind,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::time::MonotonicNs;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::config::{HostConnectPolicy, VerificationMode};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ChangeDisplayStreamingParamRequest, ConnectionType, ControlTrack,
    DEFAULT_SESSION_NAME, DesktopStreamingHmdEvent, DisplayResolution, DisplayStreamingParam,
    SessionActionType, SessionParam, SetStreamingSessionParamResponse,
    StartDisplayStreamingRequest, TrackDirection, TransportParam,
    UpdateDesktopStreamingStatisticsEvent, VideoTrack,
};
use tokio::io::AsyncReadExt;

use super::harness::*;
use crate::in_memory_vdisp;

// =============================================================================
// 测试 4：物理屏 60Hz / 虚拟屏 90Hz 协商上限 + 多线程 Tokio 非阻塞回收
// + push_fps >1s 归零 + DesktopStreamingHmdEvent Wi-Fi 遥测贯通验证
// =============================================================================

#[test]
fn physical_60hz_cap_and_hmd_wifi_telemetry_parsing_unit() {
    assert_eq!(PHYSICAL_DESKTOP_MAX_STREAM_FPS, 60);
    assert_eq!(VIRTUAL_DESKTOP_MAX_STREAM_FPS, 90);
    assert_eq!(clamp_desktop_stream_fps(120, false), 60);
    assert_eq!(clamp_desktop_stream_fps(90, false), 60);
    assert_eq!(clamp_desktop_stream_fps(60, false), 60);
    assert_eq!(clamp_desktop_stream_fps(120, true), 90);
    assert_eq!(clamp_desktop_stream_fps(90, true), 90);

    let phys = PhysicalDisplayInfo {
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
    };
    let wire = phys.to_wire_display_info();
    assert_eq!(
        wire.refresh_rate_khz, 60,
        "120Hz 物理屏对外协商上报必须封顶 60Hz"
    );

    let hmd_ev = DesktopStreamingHmdEvent {
        wireless_channel: "149".to_owned(),
        wireless_rssi: "-48".to_owned(),
        wireless_speed: "1201".to_owned(),
        wireless_frequency: "5745".to_owned(),
        usb_type: String::new(),
        usb_speed: String::new(),
        display_names: vec!["DP-2".to_owned()],
        display_id: vec!["pico_phys_0".to_owned()],
    };
    let parsed = parse_hmd_link_telemetry(&hmd_ev);
    assert_eq!(parsed.wifi_band.as_deref(), Some("5 GHz"));
    assert_eq!(parsed.wifi_channel.as_deref(), Some("149"));
    assert_eq!(parsed.wifi_link_speed.as_deref(), Some("1201 Mbps"));
    assert_eq!(parsed.wifi_rssi_dbm, Some(-48));
    assert_eq!(parsed.wired_bandwidth, None);

    let hmd_6g = DesktopStreamingHmdEvent {
        wireless_channel: "37".to_owned(),
        wireless_rssi: "-52 dBm".to_owned(),
        wireless_speed: "2402 Mbps".to_owned(),
        wireless_frequency: "6135 MHz".to_owned(),
        usb_type: "USB 3.2".to_owned(),
        usb_speed: "5000".to_owned(),
        display_names: Vec::new(),
        display_id: Vec::new(),
    };
    let parsed_6g = parse_hmd_link_telemetry(&hmd_6g);
    assert_eq!(parsed_6g.wifi_band.as_deref(), Some("6 GHz"));
    assert_eq!(parsed_6g.wifi_channel.as_deref(), Some("37"));
    assert_eq!(parsed_6g.wifi_link_speed.as_deref(), Some("2402 Mbps"));
    assert_eq!(parsed_6g.wifi_rssi_dbm, Some(-52));
    assert_eq!(
        parsed_6g.wired_bandwidth.as_deref(),
        Some("USB 3.2 · 5 Gbps")
    );
}

struct BurstThenStallProvider {
    remaining: usize,
    stall_block_on_stop: Arc<AtomicBool>,
    rgba: Vec<u8>,
}
impl DesktopFrameProvider for BurstThenStallProvider {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedDesktopFrame>, String> {
        if self.remaining > 0 {
            self.remaining -= 1;
            std::thread::sleep(Duration::from_millis(10));
            return Ok(Some(CapturedDesktopFrame {
                tier: DesktopCaptureTier::WlrScreencopy,
                width: 128,
                height: 128,
                timestamp_ns: MonotonicNs::now(),
                damage_rects: Vec::new(),
                backing: CapturedFrameBacking::CpuPixels {
                    pixels: self.rgba.clone(),
                    stride_bytes: 128 * 4,
                    vk_format: vk::Format::R8G8B8A8_UNORM,
                    swap_rb: false,
                    flip_y: false,
                },
            }));
        }
        if self.stall_block_on_stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(120));
            return Ok(None);
        }
        std::thread::sleep(timeout.min(Duration::from_millis(20)));
        Ok(None)
    }
}

#[test]
fn multithreaded_runtime_hmd_wifi_telemetry_push_fps_zeroing_and_nonblocking_stop() {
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
        let slow_stop_flag = Arc::new(AtomicBool::new(false));
        let slow_stop_for_factory = Arc::clone(&slow_stop_flag);
        let provider_spawn_count = Arc::new(AtomicUsize::new(0));
        let provider_spawn_for_factory = Arc::clone(&provider_spawn_count);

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
        cfg.audio_backend = Some(Box::new(NullAudioBackend));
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
        cfg.shm_name = format!("pico-perf-60fps-{}", std::process::id());
        cfg.virtual_display_provider = Some(Arc::new(
            in_memory_vdisp::InMemoryVirtualOutputProvider::new(),
        ));
        cfg.desktop_frame_provider_factory = Some(Arc::new(move |_ctx, _w, _h| {
            provider_spawn_for_factory.fetch_add(1, Ordering::AcqRel);
            Ok(Box::new(BurstThenStallProvider {
                remaining: 6,
                stall_block_on_stop: Arc::clone(&slow_stop_for_factory),
                rgba: [180u8, 60, 40, 255].repeat(128 * 128),
            }))
        }));

        let agent = start_agent_runtime(cfg)
            .await
            .expect("启动隔离 pico-agent 运行时失败");
        let mut hmd = MockHmd::connect_and_authorize(agent.main_tcp_addr).await;

        // 1) 请求以 120Hz 启动物理屏桌面串流，验证被封顶到 60Hz / 81,920 kbps
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
                request_id: "req-start-4k120".to_owned(),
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
                    let p = resp
                        .streaming_params
                        .first()
                        .expect("StartDisplayStreamingResponse 应返回协商参数");
                    assert_eq!(p.frame_rate, 60, "物理屏 120Hz 请求必须被封顶到 60Hz");
                    assert_eq!(
                        p.bitrate_kbps, 81_920,
                        "物理屏 4K@120 请求码率必须同步收敛到 81,920 kbps"
                    );
                    got_start_resp = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req)) => {
                    let sp = req.session_param.as_ref().expect("缺少 session_param");
                    let vt = sp.video_tracks.first().expect("缺少桌面 video_track");
                    let ct = sp.control_track.as_ref().expect("缺少 control_track");
                    hmd.send_ch1(&Ch1EventEnvelope::Auth(
                        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
                            SetStreamingSessionParamResponse {
                                request_id: req.request_id.clone(),
                                action_type: SessionActionType::Desktop.as_i32(),
                                session_param: Some(SessionParam {
                                    session_id: sp.session_id.clone(),
                                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                                    audio_tracks: Vec::new(),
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

        // 验证 ChangeDisplayStreamingParamRequest 对物理屏同样封顶 60Hz
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::ChangeDisplayStreamingParamRequest(ChangeDisplayStreamingParamRequest {
                request_id: "req-chg-90".to_owned(),
                streaming_params: vec![DisplayStreamingParam {
                    display_id: "pico_phys_0".to_owned(),
                    resolution: Some(DisplayResolution {
                        width: 3840.0,
                        height: 2160.0,
                        scale: 1.0,
                    }),
                    frame_rate: 90,
                    bitrate_kbps: 122_880,
                    reason: None,
                    capture_resolution: None,
                }],
            }),
        ))
        .await;
        loop {
            if let Ch1EventEnvelope::Auth(AuthCh1Event::ChangeDisplayStreamingParamResponse(resp)) =
                hmd.recv_next_ch1().await
            {
                let p = resp
                    .streaming_params
                    .first()
                    .expect("ChangeDisplayStreamingParamResponse 应返回参数");
                assert_eq!(p.frame_rate, 60, "物理屏变更 90Hz 仍应封顶 60Hz");
                assert_eq!(p.bitrate_kbps, 81_920);
                break;
            }
        }

        // 验证新增虚拟屏保持最高 90Hz 上限
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "req-add-vd-90".to_owned(),
                frame_rate: 90,
            }),
        ))
        .await;
        loop {
            if let Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(resp)) =
                hmd.recv_next_ch1().await
            {
                let di = resp
                    .display_info
                    .expect("AddVirtualDisplayResponse 应返回 DisplayInfo");
                assert_eq!(di.refresh_rate_khz, 90, "虚拟屏必须保持最高 90Hz");
                break;
            }
        }

        // 2) 注入 DesktopStreamingHmdEvent 与 UpdateDesktopStreamingStatisticsEvent
        hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DesktopStreamingHmd(
            DesktopStreamingHmdEvent {
                wireless_channel: "149".to_owned(),
                wireless_rssi: "-48".to_owned(),
                wireless_speed: "1201".to_owned(),
                wireless_frequency: "5745".to_owned(),
                usb_type: String::new(),
                usb_speed: String::new(),
                display_names: vec!["DP-2".to_owned()],
                display_id: vec!["pico_phys_0".to_owned()],
            },
        )))
        .await;

        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::UpdateDesktopStreamingStatistics(UpdateDesktopStreamingStatisticsEvent {
                total_rx_bitrate_kbps: 42_000,
                fps: 59,
                clock_offset_ms: 0,
                latency_or_decode_ms: 7,
                adjusted_ts_delta_ms: 0,
                display_stats: Vec::new(),
                active_flag_or_version: 1,
            }),
        ))
        .await;

        // 消费掉头显端收到的视频包，等待 6 帧全部推送完成并出现非零 push_fps + Wi-Fi 遥测
        let mut saw_nonzero_push_fps = false;
        let mut saw_all_burst_frames = false;
        let mut saw_wifi_telemetry = false;
        let poll_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < poll_deadline
            && !(saw_nonzero_push_fps && saw_all_burst_frames && saw_wifi_telemetry)
        {
            let mut drain = [0u8; 32768];
            let _ = tokio::time::timeout(Duration::from_millis(25), hmd.stream.read(&mut drain))
                .await;
            let snap = fetch_fresh_gui_snapshot(&gui_sock).await;
            let st = &snap.streaming_telemetry;
            if st.push_fps > 0.0 {
                saw_nonzero_push_fps = true;
            }
            if st.pushed_frame_count >= 6 {
                saw_all_burst_frames = true;
            }
            if st.wifi_band.as_deref() == Some("5 GHz")
                && st.wifi_channel.as_deref() == Some("149")
                && st.wifi_link_speed.as_deref() == Some("1201 Mbps")
                && st.wifi_rssi_dbm == Some(-48)
                && st.hmd_reported_fps == 59
                && st.target_fps == 60
            {
                saw_wifi_telemetry = true;
            }
        }
        assert!(saw_nonzero_push_fps, "初始推送后应观察到非零 push_fps");
        assert!(saw_all_burst_frames, "应等待 6 帧突发全部推送完成后再开始停帧计时");
        assert!(
            saw_wifi_telemetry,
            "DesktopStreamingHmdEvent 注入后状态快照必须呈现 Wi-Fi 频段/信道/速率/RSSI 与协商/头显帧率"
        );

        // 3) 停帧超过 1.25 秒，验证 push_fps 与 push_bitrate_kbps 准确衰减归零，同时保留 target_fps 与 hmd_reported_fps
        tokio::time::sleep(Duration::from_millis(1250)).await;
        let stalled_snap = fetch_fresh_gui_snapshot(&gui_sock).await;
        let st = &stalled_snap.streaming_telemetry;
        assert_eq!(st.mode, ActiveStreamingMode::Desktop);
        assert_eq!(
            st.push_fps, 0.0,
            "超过 1 秒无新帧后 push_fps 必须归零（当前 {}）",
            st.push_fps
        );
        assert_eq!(st.push_bitrate_kbps, 0);
        assert_eq!(st.target_fps, 60);
        assert_eq!(st.hmd_reported_fps, 59);
        assert!(
            st.desktop_displays
                .iter()
                .all(|d| d.fps == 0 && d.target_fps == 60),
            "单屏停帧后实际 fps 必须归零且保留 target_fps=60: {:?}",
            st.desktop_displays
        );
        assert_eq!(st.wifi_band.as_deref(), Some("5 GHz"));
        assert_eq!(st.wifi_link_speed.as_deref(), Some("1201 Mbps"));
        assert_eq!(st.wifi_rssi_dbm, Some(-48));

        // 4) 开启慢收尾标志并请求优雅停机，验证多线程 Tokio 异步回收无挂死、无悬空线程
        slow_stop_flag.store(true, Ordering::Release);
        agent.shutdown().await;
        assert_eq!(provider_spawn_count.load(Ordering::Acquire), 1);
    });
}
