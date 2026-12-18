use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::unix::fs as unix_fs;
use std::os::unix::io::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pico_agent::audio::{
    AUDIO_PCM_10MS_BYTES, AudioBridge, AudioError, AudioGateDecision, AudioIoBackend,
    DownlinkCaptureMode, PcmFrame10ms, build_pipewire_48khz_s16le_pod,
};
use pico_agent::capabilities::{
    encode_wl_message, encode_wl_string, probe_host_capabilities, probe_wayland_socket,
};
use pico_agent::clipboard::{
    ClipboardBackend, ClipboardError, ClipboardSyncController, LocalClipboardOutcome,
    RemoteClipboardOutcome,
};
use pico_agent::daemon_core::make_diag_log;
use pico_agent::discovery::{
    DiscoveryEvent, MdnsDiscoveryConfig, UdpDiscoveryConfig, build_mdns_service_info,
    convert_mdns_resolved, spawn_udp_discovery,
};
use pico_agent::gui_ipc::{
    DIAGNOSTIC_LOG_RING_CAPACITY, DiagnosticLogRing, read_control_frame, write_control_frame,
};
use pico_agent::media_gate::MediaSessionGate;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::openxr_runtime::{OpenXrRuntimeSwitcher, OpenXrSwitchError, OpenXrSwitchValidator};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};
use pico_ipc::control::{
    AudioOutputMode, ControlClientMessage, ControlCommand, ControlHandshake, ControlServerMessage,
    DiagnosticFrame, DiagnosticLogLevel, OpenXrRuntimeChoice,
};
use pico_ipc::render::{
    AcquireSwapchainImageRequest, BeginFrameRequest, CreateSessionRequest, CreateSwapchainRequest,
    DestroySessionRequest, DestroySwapchainRequest, EndFrameRequest, FrameSyncDesc,
    ProjectionLayerDesc, ProjectionViewDesc, ReleaseSwapchainImageRequest, RenderClientError,
    RenderHandshakeRequest, RenderIpcClient, RenderRpcError, SwapchainBacking,
    SwapchainSubImageRect, WaitFrameRequest, WaitSwapchainImageRequest,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::scm_rights::{recv_json_with_fds, send_json_with_fds};
use pico_ipc::shm::{
    ControllerInputState, EyeGazeState, HandSkeletonState, MotionPoseState, PoseFrameData, Posef,
    Quatf, TrackingShmReader, Vec3f,
};
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;
use pico_protocol::clipboard::{
    ClipboardMimeKind, MAX_CLIPBOARD_PAYLOAD_BYTES, NormalizedClipboard, RawClipboardCandidate,
};
use pico_protocol::discovery::encode_udp_discovery;
use tokio::net::{UdpSocket, UnixStream};
use tokio::sync::{mpsc, oneshot};

fn count_fds_matching(needle: &str) -> usize {
    fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter(|entry| {
            fs::read_link(entry.path())
                .ok()
                .is_some_and(|target| target.to_string_lossy().contains(needle))
        })
        .count()
}

fn test_runtime_config(tmp: &tempfile::TempDir) -> AgentRuntimeConfig {
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("pico-rs"));
    let mut cfg = AgentRuntimeConfig::production(runtime_paths);
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.shm_name = format!("pico-subsys-{}", std::process::id());
    cfg
}

// =============================================================================
// 1. 5,000 条 Trace 日志洪峰压测 + 动态 SetLogLevel + TrackingTelemetry + SetSystemOpenXrRuntime
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gui_sock_5000_trace_log_flood_set_log_level_tracking_telemetry_and_openxr_toggle() {
    // 1) 纯 256 槽环形缓冲按订阅级别过滤与丢弃计数验证
    let mut warn_ring =
        DiagnosticLogRing::new(DIAGNOSTIC_LOG_RING_CAPACITY, DiagnosticLogLevel::Warn);
    for i in 0..5_000 {
        assert!(!warn_ring.push(make_diag_log(
            DiagnosticLogLevel::Trace,
            "flood",
            format!("trace-{i}")
        )));
    }
    assert_eq!(warn_ring.dropped_logs(), 0);
    assert!(warn_ring.is_empty());
    assert!(warn_ring.push(make_diag_log(
        DiagnosticLogLevel::Error,
        "crit",
        "must-keep"
    )));
    let (dropped, batch) = warn_ring.drain_batch(64).unwrap();
    assert_eq!(dropped, 0);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].message, "must-keep");

    // 2) 启动真实 gui.sock 服务端（带注入到 TempDir 的 OpenXrRuntimeSwitcher）
    let tmp = tempfile::tempdir().unwrap();
    let fake_pico_so = tmp.path().join("libopenxr_pico.so");
    fs::write(&fake_pico_so, b"ELF-TEST").unwrap();
    let active_rt_path = tmp.path().join("openxr/1/active_runtime.json");
    let pico_manifest_path = tmp.path().join("pico-rs/openxr_pico_manifest.json");

    let mut cfg = test_runtime_config(&tmp);
    cfg.openxr_switcher = Some(OpenXrRuntimeSwitcher::new(
        active_rt_path.clone(),
        pico_manifest_path.clone(),
        fake_pico_so.clone(),
    ));
    let agent = start_agent_runtime(cfg).await.unwrap();

    // 验证 pico-ipc 原生同步 send_json_with_fds / recv_json_with_fds 可直接与 gui.sock 字节级互通
    let gui_sock_path = agent.runtime_paths.gui_socket();
    let sync_path = gui_sock_path.clone();
    tokio::task::spawn_blocking(move || {
        let sync_sock = StdUnixStream::connect(&sync_path).unwrap();
        send_json_with_fds(
            &sync_sock,
            &ControlClientMessage::Handshake(ControlHandshake {
                client_version: IpcVersion::CURRENT,
                initial_log_level: DiagnosticLogLevel::default(),
            }),
            &[],
        )
        .unwrap();
        let (ack, fds): (ControlServerMessage, Vec<OwnedFd>) =
            recv_json_with_fds(&sync_sock).unwrap();
        assert!(fds.is_empty());
        assert!(matches!(ack, ControlServerMessage::HandshakeAck(_)));
        send_json_with_fds(&sync_sock, &ControlClientMessage::Detach, &[]).unwrap();
    })
    .await
    .unwrap();

    // 连入主测试异步 GUI 客户端（握手默认级别为 Warn）
    let mut client = UnixStream::connect(&gui_sock_path).await.unwrap();
    write_control_frame(
        &mut client,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }),
    )
    .await
    .unwrap();
    let initial_rev = match read_control_frame::<_, ControlServerMessage>(&mut client)
        .await
        .unwrap()
    {
        ControlServerMessage::HandshakeAck(ack) => {
            assert!(!ack.initial_state.openxr_runtime.is_pico_active);
            ack.initial_state.revision
        }
        other => panic!("期望 HandshakeAck, 实际: {other:?}"),
    };

    // 处于 Warn 订阅级别时发送 Trace 日志必须被过滤，不会产生任何丢弃；
    // 通过同通道只读查询确认事件循环已消费完该条日志后再经 gui.sock 切换至 Trace 订阅，消除跨通道 select 竞态。
    agent
        .control_tx
        .send(RuntimeControlCommand::PushDiagnosticLog(make_diag_log(
            DiagnosticLogLevel::Trace,
            "filter",
            "should-be-filtered-at-warn",
        )))
        .await
        .unwrap();
    let (barrier_tx, barrier_rx) = tokio::sync::oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QueryDesktopWorkerBitrates(
            barrier_tx,
        ))
        .await
        .unwrap();
    let _ = barrier_rx.await.unwrap();

    // 发送 ControlCommand::SetLogLevel { min_level: Trace } 实时切换至 Trace 订阅
    let (mut client_reader, mut client_writer) = client.into_split();
    write_control_frame(
        &mut client_writer,
        &ControlClientMessage::Request {
            request_id: 900,
            command: ControlCommand::SetLogLevel {
                min_level: DiagnosticLogLevel::Trace,
            },
        },
    )
    .await
    .unwrap();
    loop {
        match read_control_frame::<_, ControlServerMessage>(&mut client_reader)
            .await
            .unwrap()
        {
            ControlServerMessage::StateSnapshot(_) => continue,
            ControlServerMessage::Response {
                request_id: 900,
                result: Ok(()),
            } => break,
            other => panic!("SetLogLevel 应返回成功响应, 实际: {other:?}"),
        }
    }

    // 测试 ControlCommand::SetSystemOpenXrRuntime { activate_pico: true } 切换系统 OpenXR 运行时
    write_control_frame(
        &mut client_writer,
        &ControlClientMessage::Request {
            request_id: 901,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: true,
            },
        },
    )
    .await
    .unwrap();

    // 发布一条真实 PICOTRK2 追踪位姿，验证 TrackingTelemetryView 与 DiagnosticFrame::TrackingTelemetry
    let grant = agent.media_gate.grant();
    agent.shm_writer.publish_pose(
        grant.generation(),
        &PoseFrameData {
            sample_time: MonotonicNs::from_raw_ns(123_456_789),
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: Quatf {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    },
                    position: Vec3f {
                        x: 0.25,
                        y: 1.68,
                        z: -0.4,
                    },
                },
                linear_velocity: Vec3f {
                    x: 0.1,
                    y: 0.0,
                    z: -0.2,
                },
                angular_velocity: Vec3f::default(),
                flags: 0x0F,
            },
            left_controller: ControllerInputState {
                active: 1,
                ..ControllerInputState::default()
            },
            right_controller: ControllerInputState::default(),
            left_hand: HandSkeletonState {
                active: 1,
                ..HandSkeletonState::default()
            },
            right_hand: HandSkeletonState::default(),
            eye_gaze: EyeGazeState {
                active: 1,
                ..EyeGazeState::default()
            },
            ..PoseFrameData::default()
        },
    );
    agent
        .control_tx
        .send(RuntimeControlCommand::PublishTrackingTelemetryNow)
        .await
        .unwrap();

    // 洪峰压测：一次性注入 5,000 条 Trace 日志，同时并发触发 10 条控制命令与最新快照更新
    let burst: Vec<_> = (0..5_000)
        .map(|i| make_diag_log(DiagnosticLogLevel::Trace, "flood", format!("trace-msg-{i}")))
        .collect();
    agent
        .control_tx
        .send(RuntimeControlCommand::PushDiagnosticLogBurst(burst))
        .await
        .unwrap();

    for req_id in 1u64..=10u64 {
        write_control_frame(
            &mut client_writer,
            &ControlClientMessage::Request {
                request_id: req_id,
                command: ControlCommand::UpdateConnectPolicy {
                    confirm_wireless_connect: req_id % 2 == 0,
                    auto_connect: req_id == 10,
                    auto_km_reverse_control: req_id == 10,
                },
            },
        )
        .await
        .unwrap();
    }

    let (rev_tx, rev_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::PublishSnapshotNow(rev_tx))
        .await
        .unwrap();
    let expected_latest_rev = rev_rx.await.unwrap();
    assert!(expected_latest_rev > initial_rev);

    let mut got_responses = Vec::new();
    let mut total_dropped_logs = 0u64;
    let mut latest_snapshot = None;
    let mut saw_tracking_telemetry = false;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let msg: ControlServerMessage = read_control_frame(&mut client_reader).await.unwrap();
            match msg {
                ControlServerMessage::Response { request_id, result } => {
                    assert!(result.is_ok(), "请求 {request_id} 返回意外错误: {result:?}");
                    got_responses.push(request_id);
                }
                ControlServerMessage::StateSnapshot(snap) => {
                    latest_snapshot = Some(*snap);
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::LogBatch {
                    dropped_logs,
                    ..
                }) => {
                    total_dropped_logs = total_dropped_logs.saturating_add(dropped_logs);
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
                    telemetry,
                    ..
                }) => {
                    if telemetry.hmd_online
                        && telemetry.left_controller_online
                        && telemetry.hand_tracking_active
                        && telemetry.eye_tracking_active
                    {
                        saw_tracking_telemetry = true;
                    }
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::LinkTelemetry { .. })
                | ControlServerMessage::Diagnostic(DiagnosticFrame::StreamingTelemetry {
                    ..
                }) => {}
                ControlServerMessage::HandshakeAck(_) => {}
            }

            let reached_latest = if got_responses.len() == 11 {
                let server_latest_rev = agent.state_rx.borrow().revision.max(expected_latest_rev);
                latest_snapshot
                    .as_ref()
                    .is_some_and(|s| s.revision >= server_latest_rev)
            } else {
                false
            };
            if got_responses.len() == 11
                && total_dropped_logs > 0
                && reached_latest
                && saw_tracking_telemetry
            {
                break;
            }
        }
    })
    .await
    .expect("5,000 条 Trace 洪峰下必须收到全部命令响应、dropped_logs>0、追踪遥测与最新状态快照");

    got_responses.sort();
    let mut expected_ids: Vec<u64> = (1u64..=10u64).collect();
    expected_ids.push(901);
    assert_eq!(got_responses, expected_ids);
    assert!(
        total_dropped_logs >= 4_000,
        "256 槽环形缓冲在 5,000 条洪峰下应丢弃大量低优日志，实际 dropped_logs={total_dropped_logs}"
    );
    let final_snap = latest_snapshot.unwrap();
    assert!(final_snap.revision >= expected_latest_rev);
    assert!(final_snap.connect_policy.auto_connect);
    assert!(final_snap.openxr_runtime.is_pico_active);
    assert!(final_snap.tracking_telemetry.hmd_online);
    assert_eq!(
        final_snap.tracking_telemetry.hmd_position,
        [0.25, 1.68, -0.4]
    );

    drop(grant);
    write_control_frame(&mut client_writer, &ControlClientMessage::Detach)
        .await
        .unwrap();
    drop(client_writer);
    drop(client_reader);

    agent.shutdown().await;
}

// =============================================================================
// 2. openxr.sock RenderRpc 四态 SwapchainSlotTracker、非法顺序报错与 SCM_RIGHTS 零 FD 泄漏
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openxr_sock_render_rpc_four_state_tracker_errors_and_scm_rights_zero_fd_leak() {
    // 校验 OpenXR 1.x API 版本常量及 libloading 正常加载系统共享库（防止编译期与 ABI 脱节）
    assert_eq!(openxr_sys::CURRENT_API_VERSION.major(), 1);
    let _vk_probe = unsafe { libloading::Library::new("libvulkan.so.1") };

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_runtime_config(&tmp);
    cfg.swapchain_alloc_mode = SwapchainAllocMode::HeadlessGpuFd {
        slot_count: 2,
        has_sync_semaphore: true,
    };
    cfg.frame_consume_mode = FrameConsumeMode::Deferred;

    let agent = start_agent_runtime(cfg).await.unwrap();
    let openxr_sock = agent.runtime_paths.openxr_socket();
    let control_tx = agent.control_tx.clone();

    assert_eq!(count_fds_matching("pico-swapchain-"), 0);

    let sock_for_client = openxr_sock.clone();
    let ctrl_for_client = control_tx.clone();
    let rt_handle = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || {
        let stream = StdUnixStream::connect(&sock_for_client).unwrap();
        let mut client = RenderIpcClient::new(stream);

        let (hs_ok, hs_fds) = client
            .call(
                &RenderHandshakeRequest {
                    client_version: IpcVersion::CURRENT,
                    application_name: "openxr-agent-test".to_owned(),
                    attach_client_token: None,
                },
                &[],
            )
            .unwrap();
        assert_eq!(hs_ok.negotiated_version, IpcVersion::CURRENT);
        assert_eq!(hs_fds.len(), 1);
        let _shm_reader = TrackingShmReader::from_readonly_fd(hs_fds[0].as_fd()).unwrap();

        let (sess_ok, _) = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0x42; 16],
                },
                &[],
            )
            .unwrap();
        let sid = sess_ok.session_id;

        let (sc_ok, sc_fds) = client
            .call(
                &CreateSwapchainRequest {
                    session_id: sid,
                    width: 512,
                    height: 512,
                    format: 43,
                    array_size: 1,
                    sample_count: 1,
                    usage_flags: 1,
                },
                &[],
            )
            .unwrap();
        let sc_id = sc_ok.swapchain_id;
        assert!(matches!(
            sc_ok.backing,
            SwapchainBacking::ImportedGpuImages {
                ref images,
                has_sync_semaphore: true
            } if images.len() == 2
        ));
        assert_eq!(sc_fds.len(), 3);

        let (tx, rx) = oneshot::channel();
        rt_handle.block_on(async {
            ctrl_for_client
                .send(RuntimeControlCommand::QueryHeldOpenXrFds(tx))
                .await
                .unwrap();
        });
        assert_eq!(rt_handle.block_on(rx).unwrap(), 3);

        // 非法顺序报错校验
        assert!(matches!(
            client.call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 1_000_000,
                },
                &[],
            ),
            Err(RenderClientError::Server(
                RenderRpcError::InvalidSlotTransition { .. }
            ))
        ));
        assert!(matches!(
            client.call(
                &ReleaseSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            ),
            Err(RenderClientError::Server(
                RenderRpcError::InvalidSlotTransition { .. }
            ))
        ));
        assert!(matches!(
            client.call(&BeginFrameRequest { session_id: sid }, &[]),
            Err(RenderClientError::Server(
                RenderRpcError::ProtocolViolation { .. }
            ))
        ));

        // 正常四态流转：Acquire -> Wait -> Release -> WaitFrame -> BeginFrame -> EndFrame -> complete_consume
        let (acq0, _) = client
            .call(
                &AcquireSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        assert_eq!(acq0.slot_index, 0);

        assert!(matches!(
            client.call(
                &ReleaseSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            ),
            Err(RenderClientError::Server(
                RenderRpcError::InvalidSlotTransition { .. }
            ))
        ));

        let (wait0, _) = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 1_000_000,
                },
                &[],
            )
            .unwrap();
        assert_eq!(wait0.slot_index, 0);

        assert!(matches!(
            client.call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 1_000_000,
                },
                &[],
            ),
            Err(RenderClientError::Server(
                RenderRpcError::InvalidSlotTransition { .. }
            ))
        ));

        let (rel0, _) = client
            .call(
                &ReleaseSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        assert_eq!(rel0.released_slot_index, 0);

        let (acq1, _) = client
            .call(
                &AcquireSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        assert_eq!(acq1.slot_index, 1);

        let (wf, _) = client
            .call(&WaitFrameRequest { session_id: sid }, &[])
            .unwrap();
        assert!(wf.should_render);
        let _ = client
            .call(&BeginFrameRequest { session_id: sid }, &[])
            .unwrap();
        let (ef, _) = client
            .call(
                &EndFrameRequest {
                    session_id: sid,
                    display_time: wf.predicted_display_time,
                    layers: vec![ProjectionLayerDesc {
                        views: vec![ProjectionViewDesc {
                            sub_image: SwapchainSubImageRect {
                                swapchain_id: sc_id,
                                array_index: 0,
                                x: 0,
                                y: 0,
                                width: 512,
                                height: 512,
                            },
                            orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                            position_xyz: [0.0, 0.0, 0.0],
                            fov_radians: [-0.8, 0.8, 0.8, -0.8],
                        }],
                        render_head_pose: None,
                    }],
                    sync: FrameSyncDesc::default(),
                },
                &[],
            )
            .unwrap();
        assert_eq!(ef.in_flight_slots, vec![(sc_id, 0)]);

        // Slot 0 已 Release 并进入 InFlightConsumer，Slot 1 处于 AcquiredByApp：
        // 按 OpenXR 1.0 Section 10.7，再次 Acquire 可预约在途的 Slot 0，但连续持满全部 2 槽后再 Acquire 必须报 InvalidSlotTransition
        let (acq_inflight, _) = client
            .call(
                &AcquireSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        assert_eq!(acq_inflight.slot_index, 0);

        assert!(matches!(
            client.call(
                &AcquireSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            ),
            Err(RenderClientError::Server(
                RenderRpcError::InvalidSlotTransition { .. }
            ))
        ));

        // 先完成队首 Slot 1 的 Wait + Release，使预约的 Slot 0 成为队首；消费完成前 timeout=0 必须返回 timed_out=true
        let (wait1, _) = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 1_000_000,
                },
                &[],
            )
            .unwrap();
        assert_eq!(wait1.slot_index, 1);
        assert!(!wait1.timed_out);
        let (rel1, _) = client
            .call(
                &ReleaseSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        assert_eq!(rel1.released_slot_index, 1);

        let (wait_pending, _) = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 15_000_000,
                },
                &[],
            )
            .unwrap();
        assert_eq!(wait_pending.slot_index, 0);
        assert!(
            wait_pending.timed_out,
            "CompleteOpenXrConsume 前 WaitSwapchainImage 超时应返回 timed_out=true"
        );

        let (tx, rx) = oneshot::channel();
        rt_handle.block_on(async {
            ctrl_for_client
                .send(RuntimeControlCommand::CompleteOpenXrConsume {
                    session_id: sid,
                    swapchain_id: sc_id,
                    slot_index: 0,
                    reply: tx,
                })
                .await
                .unwrap();
        });
        rt_handle.block_on(rx).unwrap().unwrap();

        let (wait_ready, _) = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 1_000_000,
                },
                &[],
            )
            .unwrap();
        assert_eq!(wait_ready.slot_index, 0);
        assert!(!wait_ready.timed_out);

        // 双目独立 Swapchain 原子校验回归：左眼已 Release 进入 ReleasedReady 而右眼尚未 Release 时，
        // EndFrame 必须在修改任何槽位状态前报错，绝不能将左眼提前锁进 InFlightConsumer 导致泄漏
        let (rel_left, _) = client
            .call(
                &ReleaseSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        assert_eq!(rel_left.released_slot_index, 0);

        let (sc_right_resp, _sc_right_fds) = client
            .call(
                &CreateSwapchainRequest {
                    session_id: sid,
                    width: 512,
                    height: 512,
                    format: 43,
                    array_size: 1,
                    sample_count: 1,
                    usage_flags: 1,
                },
                &[],
            )
            .unwrap();
        let sc_right = sc_right_resp.swapchain_id;

        let (wf2, _) = client
            .call(&WaitFrameRequest { session_id: sid }, &[])
            .unwrap();
        let _ = client
            .call(&BeginFrameRequest { session_id: sid }, &[])
            .unwrap();
        let make_dual_end_frame = || EndFrameRequest {
            session_id: sid,
            display_time: wf2.predicted_display_time,
            layers: vec![ProjectionLayerDesc {
                views: vec![
                    ProjectionViewDesc {
                        sub_image: SwapchainSubImageRect {
                            swapchain_id: sc_id,
                            array_index: 0,
                            x: 0,
                            y: 0,
                            width: 512,
                            height: 512,
                        },
                        orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                        position_xyz: [-0.032, 0.0, 0.0],
                        fov_radians: [-0.8, 0.8, 0.8, -0.8],
                    },
                    ProjectionViewDesc {
                        sub_image: SwapchainSubImageRect {
                            swapchain_id: sc_right,
                            array_index: 0,
                            x: 0,
                            y: 0,
                            width: 512,
                            height: 512,
                        },
                        orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                        position_xyz: [0.032, 0.0, 0.0],
                        fov_radians: [-0.8, 0.8, 0.8, -0.8],
                    },
                ],
                render_head_pose: None,
            }],
            sync: FrameSyncDesc::default(),
        };
        assert!(matches!(
            client.call(&make_dual_end_frame(), &[]),
            Err(RenderClientError::Server(
                RenderRpcError::InvalidSlotTransition { .. }
            ))
        ));

        // 补齐右眼 Acquire + Wait + Release 后在同一帧内重试 EndFrame 必须成功，证明左眼 ReleasedReady 未被破坏
        let (acq_r, _) = client
            .call(
                &AcquireSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_right,
                },
                &[],
            )
            .unwrap();
        let _ = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_right,
                    timeout_ns: 1_000_000,
                },
                &[],
            )
            .unwrap();
        let _ = client
            .call(
                &ReleaseSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_right,
                },
                &[],
            )
            .unwrap();
        let (ef2, _) = client.call(&make_dual_end_frame(), &[]).unwrap();
        assert_eq!(
            ef2.in_flight_slots,
            vec![(sc_id, 0), (sc_right, acq_r.slot_index)]
        );

        let _ = client
            .call(
                &DestroySwapchainRequest {
                    session_id: sid,
                    swapchain_id: sc_right,
                },
                &[],
            )
            .unwrap();

        let _ = client
            .call(
                &DestroySwapchainRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        let _ = client
            .call(&DestroySessionRequest { session_id: sid }, &[])
            .unwrap();

        // 模拟异常客户端断连不调 Destroy -> 服务端必须级联回收全部 FD
        let (sess2, _) = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0x99; 16],
                },
                &[],
            )
            .unwrap();
        let (_sc2, _sc2_fds) = client
            .call(
                &CreateSwapchainRequest {
                    session_id: sess2.session_id,
                    width: 256,
                    height: 256,
                    format: 43,
                    array_size: 1,
                    sample_count: 1,
                    usage_flags: 1,
                },
                &[],
            )
            .unwrap();
        drop(sc_fds);
        drop(hs_fds);
        drop(client);
    })
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (tx, rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryHeldOpenXrFds(tx))
                .await
                .unwrap();
            let held = rx.await.unwrap();
            if held == 0 && agent.state_rx.borrow().openxr_active_sessions == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("客户端断连后服务端必须释放全部 Swapchain FD 与会话");

    let leaked_swapchain_fds = count_fds_matching("pico-swapchain-");
    assert_eq!(
        leaked_swapchain_fds, 0,
        "检测到 OpenXR SCM_RIGHTS Swapchain FD 泄漏: leaked={leaked_swapchain_fds}"
    );

    agent.shutdown().await;
}

// =============================================================================
// 3. OpenXR active_runtime.json 切换与写入/校验失败自动回滚
// =============================================================================

#[derive(Debug)]
struct FailingValidator;

impl OpenXrSwitchValidator for FailingValidator {
    fn validate_after_write(
        &self,
        _active_runtime_path: &Path,
        _expected_library_path: &Path,
    ) -> Result<(), OpenXrSwitchError> {
        Err(OpenXrSwitchError::Validation("模拟写后校验失败".to_owned()))
    }
}

#[test]
fn openxr_active_runtime_json_switch_and_rollback_on_regular_file_symlink_and_absent() {
    let tmp = tempfile::tempdir().unwrap();

    let active_a = tmp.path().join("case_a/active_runtime.json");
    fs::create_dir_all(active_a.parent().unwrap()).unwrap();
    let original_bytes =
        br#"{"file_format_version":"1.0.0","runtime":{"library_path":"/opt/orig.so"}}"#;
    fs::write(&active_a, original_bytes).unwrap();

    let mut switcher_a = OpenXrRuntimeSwitcher::new(
        active_a.clone(),
        tmp.path().join("case_a/pico_manifest.json"),
        tmp.path().join("case_a/nonexistent_libopenxr_pico.so"),
    );
    assert!(switcher_a.switch_to(OpenXrRuntimeChoice::OpenXr).is_err());
    assert!(
        !fs::symlink_metadata(&active_a)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&active_a).unwrap(), original_bytes);

    let active_b = tmp.path().join("case_b/active_runtime.json");
    fs::create_dir_all(active_b.parent().unwrap()).unwrap();
    let orig_target = tmp.path().join("case_b/steamvr_openxr.json");
    let fake_steam_lib = tmp.path().join("case_b/libsteam_oxr.so");
    fs::write(&fake_steam_lib, b"ELF").unwrap();
    fs::write(
        &orig_target,
        format!(
            r#"{{"file_format_version":"1.0.0","runtime":{{"library_path":"{}"}}}}"#,
            fake_steam_lib.display()
        ),
    )
    .unwrap();
    unix_fs::symlink(&orig_target, &active_b).unwrap();

    let fake_pico_lib = tmp.path().join("case_b/libopenxr_pico.so");
    fs::write(&fake_pico_lib, b"ELF").unwrap();

    let mut switcher_b = OpenXrRuntimeSwitcher::new(
        active_b.clone(),
        tmp.path().join("case_b/pico_manifest.json"),
        fake_pico_lib.clone(),
    )
    .with_validator(Box::new(FailingValidator));
    assert!(switcher_b.switch_to(OpenXrRuntimeChoice::OpenXr).is_err());
    assert!(
        fs::symlink_metadata(&active_b)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&active_b).unwrap(), orig_target);

    let mut switcher_c = OpenXrRuntimeSwitcher::new(
        active_b.clone(),
        tmp.path().join("case_b/pico_manifest.json"),
        fake_pico_lib.clone(),
    )
    .with_steamvr_manifest(Some(orig_target.clone()));
    switcher_c.set_system_openxr_runtime(true).unwrap();
    assert!(switcher_c.is_pico_currently_active());
    let written: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&active_b).unwrap()).unwrap();
    assert_eq!(
        written["runtime"]["library_path"],
        fake_pico_lib.to_string_lossy().as_ref()
    );

    switcher_c.set_system_openxr_runtime(false).unwrap();
    assert!(!switcher_c.is_pico_currently_active());
    assert_eq!(fs::read_link(&active_b).unwrap(), orig_target);

    let active_d = tmp.path().join("case_d/active_runtime.json");
    let mut switcher_d = OpenXrRuntimeSwitcher::new(
        active_d.clone(),
        tmp.path().join("case_d/pico_manifest.json"),
        tmp.path().join("case_d/missing.so"),
    );
    assert!(switcher_d.switch_to(OpenXrRuntimeChoice::OpenXr).is_err());
    assert!(!active_d.exists());
    assert!(fs::symlink_metadata(&active_d).is_err());
}

// =============================================================================
// 4. PipeWire 48kHz 双向 PCM 音频 MediaSessionGate 世代门禁边界测试
// =============================================================================

#[derive(Debug, Default)]
struct ProbeAudioBackend {
    virtual_mic_frames: Arc<Mutex<Vec<Vec<u8>>>>,
    stops: Arc<Mutex<u32>>,
}

impl AudioIoBackend for ProbeAudioBackend {
    fn is_available(&self) -> bool {
        true
    }
    fn stop_streams(&mut self) {
        *self.stops.lock().unwrap() += 1;
    }
    fn push_virtual_mic_pcm(&mut self, pcm_s16le: &[u8]) -> Result<(), AudioError> {
        self.virtual_mic_frames
            .lock()
            .unwrap()
            .push(pcm_s16le.to_vec());
        Ok(())
    }
}

#[test]
fn pipewire_48khz_audio_bridge_enforces_bidirectional_media_session_gate() {
    // 校验真实 PipeWire SPA 48kHz/2ch/S16LE 格式 Pod 可正确序列化
    let pod_bytes = build_pipewire_48khz_s16le_pod().unwrap();
    assert!(!pod_bytes.is_empty());

    let gate = Arc::new(MediaSessionGate::new());
    let virtual_mic_frames = Arc::new(Mutex::new(Vec::new()));
    let stops = Arc::new(Mutex::new(0u32));
    let mut bridge = AudioBridge::new(
        Box::new(ProbeAudioBackend {
            virtual_mic_frames: Arc::clone(&virtual_mic_frames),
            stops: Arc::clone(&stops),
        }),
        Arc::clone(&gate),
    );
    assert_eq!(bridge.format().sample_rate_hz, 48_000);
    assert_eq!(bridge.format().channels, 2);
    assert_eq!(bridge.format().bits_per_sample, 16);

    let pcm_10ms = vec![0x11u8; AUDIO_PCM_10MS_BYTES];

    assert_eq!(
        bridge.ingest_headset_mic_pcm(0, &pcm_10ms).unwrap(),
        AudioGateDecision::BlockedUnauthorized
    );
    assert_eq!(
        bridge.ingest_headset_mic_pcm(1, &pcm_10ms).unwrap(),
        AudioGateDecision::BlockedUnauthorized
    );
    assert!(bridge.process_pc_downlink_capture(1, &pcm_10ms).is_empty());
    assert!(virtual_mic_frames.lock().unwrap().is_empty());

    let grant_1 = gate.grant();
    let g1 = grant_1.generation();
    bridge.set_streaming_active(true, None);
    assert!(bridge.ingest_headset_mic_pcm(g1, &[1, 2, 3]).is_err());
    assert_eq!(
        bridge.ingest_headset_mic_pcm(g1, &pcm_10ms).unwrap(),
        AudioGateDecision::Allowed
    );
    assert_eq!(virtual_mic_frames.lock().unwrap().len(), 1);
    let captured = bridge.process_pc_downlink_capture(g1, &pcm_10ms);
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].len(), AUDIO_PCM_10MS_BYTES);

    bridge.update_policy(AudioOutputMode::Pc, false);
    assert_eq!(
        bridge.ingest_headset_mic_pcm(g1, &pcm_10ms).unwrap(),
        AudioGateDecision::BlockedByPolicy
    );
    assert!(bridge.process_pc_downlink_capture(g1, &pcm_10ms).is_empty());

    bridge.update_policy(AudioOutputMode::Both, true);
    drop(grant_1);
    let stops_before = *stops.lock().unwrap();
    assert_eq!(
        bridge.ingest_headset_mic_pcm(g1, &pcm_10ms).unwrap(),
        AudioGateDecision::BlockedUnauthorized
    );
    assert!(bridge.process_pc_downlink_capture(g1, &pcm_10ms).is_empty());
    assert!(*stops.lock().unwrap() > stops_before);
}

// =============================================================================
// 5. Wayland 剪贴板 4-MIME 归一化与防回环死循环边界测试
// =============================================================================

#[derive(Debug, Default)]
struct MockClipboardBackend {
    candidates: Arc<Mutex<Vec<RawClipboardCandidate>>>,
    written: Arc<Mutex<Vec<NormalizedClipboard>>>,
}

impl ClipboardBackend for MockClipboardBackend {
    fn is_available(&self) -> bool {
        true
    }
    fn read_candidates(&self) -> Result<Vec<RawClipboardCandidate>, ClipboardError> {
        Ok(self.candidates.lock().unwrap().clone())
    }
    fn write_normalized(&self, content: &NormalizedClipboard) -> Result<(), ClipboardError> {
        self.written.lock().unwrap().push(content.clone());
        let echoed_mime = match content.kind {
            ClipboardMimeKind::ImagePng => "image/png",
            ClipboardMimeKind::ImageJpeg => "image/jpeg",
            ClipboardMimeKind::TextHtml => "text/html",
            ClipboardMimeKind::ApplicationRtf => "text/rtf",
            ClipboardMimeKind::TextPlain => "text/plain;charset=utf-8",
        };
        *self.candidates.lock().unwrap() = vec![RawClipboardCandidate {
            raw_mime: echoed_mime.to_owned(),
            plain_text: content.plain_text.clone(),
            payload_bytes: content.data.clone(),
        }];
        Ok(())
    }
}

#[test]
fn wayland_clipboard_4_mime_anti_loopback_and_auth_gate_boundaries() {
    let gate = Arc::new(MediaSessionGate::new());
    let candidates = Arc::new(Mutex::new(Vec::new()));
    let written = Arc::new(Mutex::new(Vec::new()));
    let mut ctrl = ClipboardSyncController::new(
        Box::new(MockClipboardBackend {
            candidates: Arc::clone(&candidates),
            written: Arc::clone(&written),
        }),
        Arc::clone(&gate),
    );

    let grant = gate.grant();
    let g = grant.generation();

    let text_ev = NormalizedClipboard::normalize("text/plain", "hello", b"")
        .unwrap()
        .to_wire_event()
        .unwrap();
    assert_eq!(
        ctrl.on_remote_event(g, &text_ev).unwrap(),
        RemoteClipboardOutcome::Blocked
    );
    assert_eq!(
        ctrl.poll_local_change(g).unwrap(),
        LocalClipboardOutcome::Blocked
    );

    ctrl.set_enabled(true);

    // M7：本机外发路径严禁将非 PNG（如未转码 JPEG）伪装为 image/png 发送
    assert!(
        NormalizedClipboard::normalize("image/png", "", &[0xFF, 0xD8, 0xFF, 0xE0, 0, 16]).is_err()
    );
    assert!(
        NormalizedClipboard::normalize("image/jpeg", "", &[0xFF, 0xD8, 0xFF, 0xE0, 0, 16]).is_err()
    );

    // M7：头显入站（HMD -> PC）合法 JPEG（带 FF D8 FF SOI 魔数）必须正常验收写入并防重复，损坏魔数则拒收
    let bad_inbound_jpeg = pico_protocol::messages::ClipboardUpdateEvent {
        index: 0,
        mime_type: "image/jpeg".to_owned(),
        text: String::new(),
        data: vec![0x00, 0x11, 0x22, 0x33],
    };
    assert!(ctrl.on_remote_event(g, &bad_inbound_jpeg).is_err());

    let valid_inbound_jpeg = pico_protocol::messages::ClipboardUpdateEvent {
        index: 0,
        mime_type: "image/jpeg".to_owned(),
        text: String::new(),
        data: vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'],
    };
    assert_eq!(
        ctrl.on_remote_event(g, &valid_inbound_jpeg).unwrap(),
        RemoteClipboardOutcome::Applied
    );
    assert_eq!(
        written.lock().unwrap().last().map(|w| w.kind),
        Some(ClipboardMimeKind::ImageJpeg)
    );
    assert_eq!(
        ctrl.on_remote_event(g, &valid_inbound_jpeg).unwrap(),
        RemoteClipboardOutcome::SuppressedDuplicate
    );
    // 写入宿主机 Wayland 的 image/jpeg 绝不会在本地轮询时被伪装成 image/png 回发给头显
    assert_eq!(
        ctrl.poll_local_change(g).unwrap(),
        LocalClipboardOutcome::Unchanged
    );

    let samples = [
        (
            "image/png",
            "",
            vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3],
        ),
        ("text/html", "hi", b"<b>hi</b>".to_vec()),
        ("application/rtf", "doc", b"{\\rtf1 doc}".to_vec()),
        ("text/plain", "plain-hello", Vec::new()),
    ];
    for (mime, text, data) in samples {
        let ev = NormalizedClipboard::normalize(mime, text, &data)
            .unwrap()
            .to_wire_event()
            .unwrap();
        assert_eq!(
            ctrl.on_remote_event(g, &ev).unwrap(),
            RemoteClipboardOutcome::Applied
        );
        assert_eq!(
            ctrl.poll_local_change(g).unwrap(),
            LocalClipboardOutcome::SuppressedLoopback
        );
        assert_eq!(
            ctrl.on_remote_event(g, &ev).unwrap(),
            RemoteClipboardOutcome::SuppressedDuplicate
        );
    }
    assert_eq!(ctrl.suppressed_loopback_count(), 4);

    *candidates.lock().unwrap() = vec![
        RawClipboardCandidate {
            raw_mime: "text/plain".to_owned(),
            plain_text: "fallback".to_owned(),
            payload_bytes: Vec::new(),
        },
        RawClipboardCandidate {
            raw_mime: "text/html".to_owned(),
            plain_text: "rich".to_owned(),
            payload_bytes: b"<i>rich</i>".to_vec(),
        },
    ];
    let emitted = match ctrl.poll_local_change(g).unwrap() {
        LocalClipboardOutcome::EmitToPeer(ev) => ev,
        other => panic!("期望 EmitToPeer, 实际: {other:?}"),
    };
    assert_eq!(emitted.index, 0);
    assert_eq!(emitted.mime_type, "text/html");
    assert_eq!(emitted.text, "rich");
    assert_eq!(emitted.data, b"<i>rich</i>");

    assert_eq!(
        ctrl.poll_local_change(g).unwrap(),
        LocalClipboardOutcome::Unchanged
    );
    assert_eq!(
        ctrl.on_remote_event(g, &emitted).unwrap(),
        RemoteClipboardOutcome::SuppressedDuplicate
    );

    let oversized_ev = pico_protocol::messages::ClipboardUpdateEvent {
        index: 0,
        mime_type: "image/png".to_owned(),
        text: String::new(),
        data: vec![0xAA; MAX_CLIPBOARD_PAYLOAD_BYTES],
    };
    assert!(ctrl.on_remote_event(g, &oversized_ev).is_err());

    drop(grant);
    assert_eq!(
        ctrl.on_remote_event(g, &text_ev).unwrap(),
        RemoteClipboardOutcome::Blocked
    );
    assert_eq!(
        ctrl.poll_local_change(g).unwrap(),
        LocalClipboardOutcome::Blocked
    );
}

// =============================================================================
// 6. UDP 61537 发现与 `mdns-sd` `_picoxrss2._tcp.local.` 服务注册/解析测试
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn udp_61537_and_mdns_sd_picoxrss2_discovery_roundtrip() {
    // 1) mdns-sd ServiceInfo 构造与 DNS-SD 解析校验（不依赖未实测 TXT 键）
    let mdns_cfg = MdnsDiscoveryConfig {
        local_service_id: "xre_6vD2Lu88".to_owned(),
        host_label: "pico-pc".to_owned(),
        advertise_ipv4: Ipv4Addr::new(192, 168, 50, 16),
        main_tcp_port: 52765,
    };
    let svc_info = build_mdns_service_info(&mdns_cfg).unwrap();
    assert_eq!(
        svc_info.get_fullname(),
        "xre_6vD2Lu88._picoxrss2._tcp.local."
    );
    assert_eq!(svc_info.get_port(), 52765);

    let resolved_ev = convert_mdns_resolved(
        "hmd_vKFJGVOr._picoxrss2._tcp.local.",
        33263,
        &[IpAddr::V4(Ipv4Addr::new(192, 168, 51, 16))],
        "xre_6vD2Lu88",
    )
    .expect("应识别头显 mDNS 服务实例");
    assert!(matches!(
        resolved_ev,
        DiscoveryEvent::HeadsetDiscovered {
            ref service_id,
            tcp_port: 33263,
            ..
        } if service_id == "hmd_vKFJGVOr"
    ));

    // 本机自身 service_id 必须被过滤忽略
    assert!(
        convert_mdns_resolved(
            "xre_6vD2Lu88._picoxrss2._tcp.local.",
            52765,
            &[IpAddr::V4(Ipv4Addr::new(192, 168, 50, 16))],
            "xre_6vD2Lu88",
        )
        .is_none()
    );

    // 2) 回环 UDP 61537 发现任务测试
    let (tx, mut rx) = mpsc::channel::<DiscoveryEvent>(16);
    let peer_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = peer_sock.local_addr().unwrap();

    let (udp_addr, udp_handle) = spawn_udp_discovery(
        UdpDiscoveryConfig {
            bind_addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            broadcast_target: peer_addr,
            broadcast_interval: Duration::from_millis(50),
            local_service_id: "xre_6vD2Lu88".to_owned(),
            main_tcp_port: 52765,
        },
        tx,
    )
    .await
    .unwrap();

    let mut recv_buf = [0u8; 256];
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), peer_sock.recv_from(&mut recv_buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 61);

    let hmd_udp = encode_udp_discovery("hmd_udp_peer", 44123).unwrap();
    peer_sock.send_to(&hmd_udp, udp_addr).await.unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        ev,
        DiscoveryEvent::HeadsetDiscovered {
            ref service_id,
            tcp_port: 44123,
            ..
        } if service_id == "hmd_udp_peer"
    ));

    udp_handle.abort();
}

// =============================================================================
// 7. 运行时动态能力探测（ash Vulkan + 标准 Wayland wp_drm_lease_device_v1 + Portal 解析）
// =============================================================================

#[test]
fn dynamic_capabilities_wayland_drm_lease_wire_probe_and_portal_parsers() {
    let tmp = tempfile::tempdir().unwrap();
    let wl_sock = tmp.path().join("mock-wayland-0");
    let listener = StdUnixListener::bind(&wl_sock).unwrap();

    let server_thread = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req_buf = [0u8; 256];
        let n = stream.read(&mut req_buf).unwrap();
        assert!(n >= 24);

        let mut reply1 = Vec::new();
        for (name, iface, ver) in [
            (1u32, "wl_data_device_manager", 3u32),
            (7u32, "wp_drm_lease_device_v1", 1u32),
        ] {
            let mut body = Vec::new();
            body.extend_from_slice(&name.to_ne_bytes());
            encode_wl_string(&mut body, iface);
            body.extend_from_slice(&ver.to_ne_bytes());
            encode_wl_message(&mut reply1, 2, 0, &body);
        }
        encode_wl_message(&mut reply1, 3, 0, &0u32.to_ne_bytes());
        stream.write_all(&reply1).unwrap();

        let n2 = stream.read(&mut req_buf).unwrap();
        assert!(n2 >= 16);

        let memfd_raw = unsafe { libc::memfd_create(c"mock-drm-fd".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(memfd_raw >= 0);
        let mock_drm_fd = unsafe { OwnedFd::from_raw_fd(memfd_raw) };

        let mut drm_fd_msg = Vec::new();
        encode_wl_message(&mut drm_fd_msg, 4, 0, &[]);
        send_raw_with_one_fd(&stream, &drm_fd_msg, mock_drm_fd.as_raw_fd());

        let mut reply2 = Vec::new();
        encode_wl_message(&mut reply2, 4, 1, &0xff00_0000u32.to_ne_bytes());
        encode_wl_message(&mut reply2, 4, 1, &0xff00_0001u32.to_ne_bytes());
        encode_wl_message(&mut reply2, 4, 2, &[]);
        encode_wl_message(&mut reply2, 5, 0, &0u32.to_ne_bytes());
        stream.write_all(&reply2).unwrap();
    });

    assert_eq!(count_fds_matching("mock-drm-fd"), 0);
    let probed = probe_wayland_socket(&wl_sock);
    server_thread.join().unwrap();

    assert!(probed.connected);
    assert!(probed.has_clipboard_protocol);
    assert!(probed.drm_lease_available);
    assert_eq!(probed.leasable_connector_count, 2);
    assert_eq!(
        count_fds_matching("mock-drm-fd"),
        0,
        "Wayland drm_fd 探测绝不能泄漏文件描述符"
    );

    let _host_caps = probe_host_capabilities();
}

fn send_raw_with_one_fd(stream: &StdUnixStream, bytes: &[u8], fd: i32) {
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast::<libc::c_void>().cast_mut(),
        iov_len: bytes.len(),
    };
    let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) as usize };
    let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(std::mem::size_of::<u64>())];
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &raw mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    hdr.msg_controllen = cmsg_space;
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&raw const hdr);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as usize;
        std::ptr::copy_nonoverlapping(
            (&raw const fd).cast::<u8>(),
            libc::CMSG_DATA(cmsg),
            std::mem::size_of::<i32>(),
        );
        let rc = libc::sendmsg(stream.as_raw_fd(), &raw const hdr, libc::MSG_NOSIGNAL);
        assert!(rc > 0);
    }
}

#[derive(Debug, Default)]
struct CaptureLifecycleProbeBackend {
    downlink_modes: Arc<Mutex<Vec<DownlinkCaptureMode>>>,
    virtual_mic_configs: Arc<Mutex<Vec<(bool, bool)>>>,
    virtual_mic_frames: Arc<Mutex<Vec<Vec<u8>>>>,
    virtual_mic_flushes: Arc<Mutex<u32>>,
    full_stops: Arc<Mutex<u32>>,
}

impl AudioIoBackend for CaptureLifecycleProbeBackend {
    fn is_available(&self) -> bool {
        true
    }

    fn stop_streams(&mut self) {
        *self.full_stops.lock().unwrap() += 1;
    }

    fn configure_downlink_capture(
        &mut self,
        mode: DownlinkCaptureMode,
        _pcm_tx: Option<mpsc::Sender<PcmFrame10ms>>,
    ) -> Result<(), AudioError> {
        self.downlink_modes.lock().unwrap().push(mode);
        Ok(())
    }

    fn configure_virtual_mic(&mut self, active: bool, muted: bool) -> Result<(), AudioError> {
        self.virtual_mic_configs
            .lock()
            .unwrap()
            .push((active, muted));
        Ok(())
    }

    fn push_virtual_mic_pcm(&mut self, pcm_s16le: &[u8]) -> Result<(), AudioError> {
        self.virtual_mic_frames
            .lock()
            .unwrap()
            .push(pcm_s16le.to_vec());
        Ok(())
    }

    fn flush_virtual_mic(&mut self) {
        *self.virtual_mic_flushes.lock().unwrap() += 1;
    }
}

#[test]
fn pipewire_capture_is_on_demand_and_inbound_headset_mic_routes_cleanly() {
    use pico_agent::audio::PipeWireAudioBackend;
    use pico_agent::channel_table::MediaChannelRole;
    use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
    use pico_agent::daemon_core::DaemonCore;
    use pico_agent::protocol_session::TransportInboundEvent;
    use pico_ipc::shm::TrackingShmWriter;
    use pico_protocol::frame::MuxFrame;

    // 1) PipeWireAudioBackend 初始化惰性无副作用，未起流时 stop_streams() 不启动任何后台线程
    let pw_gate = Arc::new(MediaSessionGate::new());
    let mut pw_backend = PipeWireAudioBackend::new(Arc::clone(&pw_gate));
    pw_backend.stop_streams();

    // 2) AudioBridge 未激活串流时不主动拉起下行采集或虚拟麦；关闭麦克风仅静音/冲刷虚拟麦，不影响下行音频切帧
    let downlink_modes = Arc::new(Mutex::new(Vec::new()));
    let virtual_mic_configs = Arc::new(Mutex::new(Vec::new()));
    let virtual_mic_flushes = Arc::new(Mutex::new(0u32));
    let full_stops = Arc::new(Mutex::new(0u32));

    let gate = Arc::new(MediaSessionGate::new());
    let mut bridge = AudioBridge::new(
        Box::new(CaptureLifecycleProbeBackend {
            downlink_modes: Arc::clone(&downlink_modes),
            virtual_mic_configs: Arc::clone(&virtual_mic_configs),
            virtual_mic_flushes: Arc::clone(&virtual_mic_flushes),
            full_stops: Arc::clone(&full_stops),
            ..CaptureLifecycleProbeBackend::default()
        }),
        Arc::clone(&gate),
    );
    assert!(downlink_modes.lock().unwrap().is_empty());
    assert!(virtual_mic_configs.lock().unwrap().is_empty());

    let grant = gate.grant();
    let g = grant.generation();
    let pcm = vec![0x55u8; AUDIO_PCM_10MS_BYTES];

    bridge.set_streaming_active(true, None);
    assert_eq!(
        downlink_modes.lock().unwrap().as_slice(),
        &[DownlinkCaptureMode::MonitorDefaultSink]
    );
    assert_eq!(
        virtual_mic_configs.lock().unwrap().as_slice(),
        &[(true, false)]
    );

    bridge.update_policy(AudioOutputMode::Both, false);
    assert_eq!(*virtual_mic_flushes.lock().unwrap(), 1);
    assert_eq!(*full_stops.lock().unwrap(), 0);
    assert_eq!(
        virtual_mic_configs.lock().unwrap().last().copied(),
        Some((true, true))
    );
    assert_eq!(bridge.process_pc_downlink_capture(g, &pcm).len(), 1);

    // 3) DaemonCore 入站 handle_media_frame：HeadsetMicInbound 路由至虚拟麦克风源，未绑定通道严格忽略
    let shm = Arc::new(TrackingShmWriter::create("pico-audio-role-test").unwrap());
    let (mut core, _rx) = DaemonCore::new(Arc::clone(&shm));
    let core_mic_frames = Arc::new(Mutex::new(Vec::new()));
    core.audio_bridge = AudioBridge::new(
        Box::new(CaptureLifecycleProbeBackend {
            virtual_mic_frames: Arc::clone(&core_mic_frames),
            ..CaptureLifecycleProbeBackend::default()
        }),
        Arc::clone(&core.media_gate),
    );

    let conn_id = core.allocate_conn_id();
    let core_grant = core.media_gate.grant();
    let session = AuthorizedSession::new(
        "PICO Test".to_owned(),
        "127.0.0.1".to_owned(),
        core_grant,
        Arc::clone(&shm),
    );
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });
    core.channel_table.register_switch_control(1, &[2]).unwrap();
    let mic_ch = core
        .channel_table
        .allocate_authorized_media_channel(MediaChannelRole::HeadsetMicInbound)
        .unwrap();

    // 入站 HeadsetMicInbound -> 送入虚拟麦克风
    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id,
        frame: MuxFrame {
            channel: mic_ch,
            payload: bytes::Bytes::from(pcm.clone()),
        },
    });
    assert_eq!(core_mic_frames.lock().unwrap().len(), 1);
    assert_eq!(core.audio_bridge.stats().headset_mic_allowed_frames, 1);

    // 未绑定通道帧 -> 严格拒收，不写入虚拟麦克风
    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id,
        frame: MuxFrame {
            channel: mic_ch + 1,
            payload: bytes::Bytes::from(pcm),
        },
    });
    assert_eq!(core_mic_frames.lock().unwrap().len(), 1);
    assert_eq!(core.audio_bridge.stats().headset_mic_allowed_frames, 1);
}

#[test]
fn diagnostic_forward_layer_captures_events_nonblocking_and_counts_overflow() {
    use pico_agent::logging::{
        DIAGNOSTIC_BRIDGE_CHANNEL_CAPACITY, DiagnosticForwardLayer, register_diagnostic_log_sink,
    };
    use std::sync::atomic::Ordering;
    use tracing_subscriber::layer::SubscriberExt;

    let (mut rx, dropped_overflow, _guard) = register_diagnostic_log_sink();
    let subscriber = tracing_subscriber::registry().with(DiagnosticForwardLayer);

    tracing::subscriber::with_default(subscriber, || {
        tracing::warn!(code = 42, "诊断转发测试告警");
        for i in 0..(DIAGNOSTIC_BRIDGE_CHANNEL_CAPACITY + 25) {
            tracing::trace!(seq = i, "溢出压测");
        }
    });

    let first = rx.try_recv().expect("必须收到首条 Warn 诊断日志");
    assert_eq!(first.level, DiagnosticLogLevel::Warn);
    assert!(first.message.contains("诊断转发测试告警"));
    assert!(first.message.contains("code=42"));

    let mut drained = 1usize;
    while rx.try_recv().is_ok() {
        drained += 1;
    }
    let overflow = dropped_overflow.load(Ordering::Acquire);
    assert_eq!(drained, DIAGNOSTIC_BRIDGE_CHANNEL_CAPACITY);
    assert_eq!(
        overflow, 26,
        "超过通道容量的 26 条日志必须非阻塞计入原子溢出计数"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gui_sock_shutdown_agent_command_replies_ok_before_exiting_and_cleans_resources() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_runtime_config(&tmp);
    let mut agent = start_agent_runtime(cfg).await.unwrap();
    let gui_sock = agent.runtime_paths.gui_socket();
    let openxr_sock = agent.runtime_paths.openxr_socket();

    // 建立一个活跃 OpenXR 会话与只读 SHM 读端，验证 ShutdownAgent 优雅清理全部资源
    let shm_ro = agent.shm_writer.export_readonly_fd().unwrap();
    let shm_reader = TrackingShmReader::from_readonly_fd(shm_ro.as_fd()).unwrap();
    let oxr_sock_for_client = openxr_sock.clone();
    let _oxr_client = tokio::task::spawn_blocking(move || {
        let stream = StdUnixStream::connect(&oxr_sock_for_client).unwrap();
        let mut client = RenderIpcClient::new(stream);
        let (_, _) = client
            .call(
                &RenderHandshakeRequest {
                    client_version: IpcVersion::CURRENT,
                    application_name: "shutdown-agent-test".to_owned(),
                    attach_client_token: None,
                },
                &[],
            )
            .unwrap();
        let (sess_ok, _) = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0xAB; 16],
                },
                &[],
            )
            .unwrap();
        assert!(sess_ok.session_id > 0);
        client
    })
    .await
    .unwrap();

    // GUI 客户端握手并发送 ControlCommand::ShutdownAgent
    let stream = UnixStream::connect(&gui_sock).await.unwrap();
    let (mut reader, mut writer) = stream.into_split();
    write_control_frame(
        &mut writer,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }),
    )
    .await
    .unwrap();
    let ack: ControlServerMessage = read_control_frame(&mut reader).await.unwrap();
    match ack {
        ControlServerMessage::HandshakeAck(ack) => {
            assert_eq!(ack.initial_state.openxr_active_sessions, 1);
        }
        other => panic!("期望 HandshakeAck，收到 {other:?}"),
    }

    write_control_frame(
        &mut writer,
        &ControlClientMessage::Request {
            request_id: 777,
            command: ControlCommand::ShutdownAgent,
        },
    )
    .await
    .unwrap();

    // 必须在连接断开前收到 request_id=777 的明确 Ok(()) 响应
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let ControlServerMessage::Response {
                request_id: 777,
                result,
            } = read_control_frame::<_, ControlServerMessage>(&mut reader)
                .await
                .expect("服务端必须在退出前先刷出 ShutdownAgent 确认响应")
            {
                assert!(
                    result.is_ok(),
                    "ShutdownAgent 应返回 Ok(())，实际={result:?}"
                );
                break;
            }
        }
    })
    .await
    .expect("等待 ShutdownAgent 确认响应超时");

    // 紧接着运行时事件循环自动完成清理并退出（无需外部 SIGTERM 或 RuntimeControlCommand::Shutdown）
    tokio::time::timeout(Duration::from_secs(3), agent.wait_stopped())
        .await
        .expect("收到 ShutdownAgent 后主事件循环必须优雅退出");

    assert!(!gui_sock.exists(), "退出后应清理 gui.sock");
    assert!(!openxr_sock.exists(), "退出后应清理 openxr.sock");
    assert_eq!(shm_reader.read_link_telemetry().session_gen, 0);

    agent.shutdown().await;
}

#[test]
fn vr_display_settings_wire_to_encode_config_session_json_and_live_status_fields() {
    use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
    use pico_agent::daemon_core::DaemonCore;
    use pico_agent::video_encoder::VideoCodecProfile;
    use pico_agent::wireless_stream::{
        VrEncodeScalingMode, VrStereoEncodeConfig, resolve_codec_profile_with_capabilities,
        resolve_supported_codec_profile_for_host,
    };
    use pico_ipc::control::{
        ConnectionStateView, ControlCommand, HostCapabilities, StreamingSettings,
        VideoAndMemoryCapabilities, VideoCodecCapability, VrCodecPreference, VrResolutionPreset,
    };
    use pico_ipc::shm::{BatteryTelemetryUpdate, TrackingShmWriter};
    use pico_protocol::media::encode_vr_game_session_config_json_with_bit_depth;

    // 1) StreamingSettings -> VrStereoEncodeConfig 映射与编码能力协商回退
    let mut settings = StreamingSettings::default();
    settings.set_game_resolution_and_clamp(VrResolutionPreset::Ultra);
    settings.set_active_game_bitrate_mbps(420);
    settings.set_game_codec_and_clamp(VrCodecPreference::Hevc10Bit);
    settings.game_frame_buffer = false;

    let caps_with_10bit = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            supported_codecs: vec![
                VideoCodecCapability::H264,
                VideoCodecCapability::Hevc,
                VideoCodecCapability::Hevc10Bit,
            ],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    let caps_h264_hevc_only = vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc];
    let caps_h264_only = vec![VideoCodecCapability::H264];

    let enc_10bit = VrStereoEncodeConfig::from_streaming_settings(
        &settings,
        VrEncodeScalingMode::LinearDirect,
        90,
    );
    assert_eq!(enc_10bit.src_eye_width, 3120);
    assert_eq!(enc_10bit.src_eye_height, 3120);
    assert_eq!(enc_10bit.total_bitrate_mbps, 420);
    assert_eq!(enc_10bit.preferred_codec, VideoCodecProfile::Hevc10Bit);

    // 完整支持 10-bit 时直接保留 HEVC 10-bit
    assert_eq!(
        resolve_codec_profile_with_capabilities(
            &caps_with_10bit.video_and_memory.supported_codecs,
            enc_10bit.preferred_codec,
        ),
        Some(VideoCodecProfile::Hevc10Bit)
    );
    // 本机 GPU 不支持 HEVC 10-bit 时安全回退到 8-bit HEVC
    assert_eq!(
        resolve_codec_profile_with_capabilities(&caps_h264_hevc_only, enc_10bit.preferred_codec),
        Some(VideoCodecProfile::Hevc8Bit)
    );
    // 仅支持 H.264 时通过 resolve_supported_codec_profile_for_host 自动降级到 H.264
    let resolved_h264 = resolve_supported_codec_profile_for_host(
        None,
        &caps_h264_only,
        VideoCodecProfile::Hevc10Bit,
    );
    assert_eq!(resolved_h264, VideoCodecProfile::H264);

    // 2) VR 会话 config_json 下发真实反映 resolution / bitrateMbps / codec / bitDepth / frameBuffer
    let cfg_json_str = encode_vr_game_session_config_json_with_bit_depth(
        &settings,
        enc_10bit.src_eye_width,
        enc_10bit.src_eye_height,
        enc_10bit.total_bitrate_mbps,
        90.0,
        "hevc",
        10,
    )
    .unwrap();
    let cfg_json: serde_json::Value = serde_json::from_str(&cfg_json_str).unwrap();
    assert_eq!(cfg_json["resolution"]["width"].as_u64(), Some(3120));
    assert_eq!(cfg_json["resolution"]["height"].as_u64(), Some(3120));
    assert_eq!(cfg_json["bitrateMbps"].as_u64(), Some(420));
    assert_eq!(cfg_json["codec"].as_str(), Some("hevc"));
    assert_eq!(cfg_json["bitDepth"].as_u64(), Some(10));
    assert_eq!(cfg_json["frameBuffer"].as_bool(), Some(false));

    // 3) DaemonCore 接入 4 项 VR 字段更新、PICOTRK2 手柄电量同步（未上报为 None）与 host_gpu_name
    let shm = Arc::new(TrackingShmWriter::create("pico-vr-status-fields-test").unwrap());
    let (mut core, _rx) = DaemonCore::new(Arc::clone(&shm));
    core.set_host_capabilities(caps_with_10bit);
    core.set_host_gpu_name(Some("Mock Vulkan GPU 16GB".to_owned()));

    core.execute_control_command(None, ControlCommand::UpdateStreamingSettings(settings))
        .expect("仅修改 4 项 VR 游戏显示字段也必须成功应用并同步编码配置");
    assert_eq!(core.current_vr_encode_config().src_eye_width, 3120);
    assert_eq!(core.current_vr_encode_config().src_eye_height, 3120);
    assert_eq!(core.current_vr_encode_config().total_bitrate_mbps, 420);
    assert_eq!(
        core.current_vr_encode_config().preferred_codec,
        VideoCodecProfile::Hevc10Bit
    );

    // 挂载授权会话：初始未收到手柄电量时必须保持 None（绝不伪造百分比）
    let conn_id = core.allocate_conn_id();
    let grant = core.media_gate.grant();
    let session = AuthorizedSession::new(
        "PICO 4 Ultra".to_owned(),
        "192.168.51.20".to_owned(),
        grant,
        Arc::clone(&shm),
    );
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    let snap_initial = core.build_current_state_view();
    assert_eq!(
        snap_initial.host_gpu_name.as_deref(),
        Some("Mock Vulkan GPU 16GB")
    );
    match &snap_initial.connection_state {
        ConnectionStateView::Authorized(a) => {
            assert_eq!(a.left_controller_battery_percent, None);
            assert_eq!(a.right_controller_battery_percent, None);
        }
        other => panic!("期望 Authorized，实际={other:?}"),
    }

    // 通过 PICOTRK2 原子槽写入左手柄 68%、右手柄未上报(0) -> 同步后左手 68%，右手仍为 None
    shm.update_battery(&BatteryTelemetryUpdate {
        hmd_percent: 82,
        left_controller_percent: 68,
        right_controller_percent: 0,
        hmd_charging: false,
        left_controller_charging: false,
        right_controller_charging: false,
    });
    let snap_with_bat = core.build_current_state_view();
    match &snap_with_bat.connection_state {
        ConnectionStateView::Authorized(a) => {
            assert_eq!(a.left_controller_battery_percent, Some(68));
            assert_eq!(a.right_controller_battery_percent, None);
        }
        other => panic!("期望 Authorized，实际={other:?}"),
    }
}

#[test]
fn review_r1_p1_vulkan_video_codec_alignment_and_openxr_failed_switch_backup_isolation() {
    use pico_agent::daemon_core::DaemonCore;
    use pico_agent::gpu_vulkan::VulkanGpuContext;
    use pico_agent::video_encoder::VideoCodecProfile;
    use pico_agent::wireless_stream::resolve_supported_codec_profile;
    use pico_ipc::control::{
        ControlCommand, HostCapabilities, StreamingSettings, VideoAndMemoryCapabilities,
        VideoCodecCapability, VideoEncoderBackendKind, VrCodecPreference,
    };
    use pico_ipc::shm::TrackingShmWriter;

    // 1) P1-1: set_host_capabilities / set_host_capabilities_and_gpu_name must call
    //    sync_vr_encode_config_from_streaming() and downgrade using Vulkan Video capabilities
    //    (not polluted by NVENC/VA-API 10-bit or AV1 in supported_codecs).
    let shm = Arc::new(TrackingShmWriter::create("pico-r1-p1-codec-align-test").unwrap());
    let (mut core, _rx) = DaemonCore::new(Arc::clone(&shm));

    let mut req_10bit = StreamingSettings::default();
    req_10bit.set_game_codec_and_clamp(VrCodecPreference::Hevc10Bit);
    core.execute_control_command(None, ControlCommand::UpdateStreamingSettings(req_10bit))
        .unwrap();
    // Before async capability probe completes, preferred is Hevc10Bit
    assert_eq!(
        core.current_vr_encode_config().preferred_codec,
        VideoCodecProfile::Hevc10Bit
    );

    // Async probe finishes: Vulkan Video only has H264/Hevc (no 10-bit)
    let caps_vk_8bit_only = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    core.set_host_capabilities(caps_vk_8bit_only);
    assert_eq!(
        core.current_vr_resolved_codec(),
        VideoCodecProfile::Hevc8Bit,
        "set_host_capabilities must re-sync vr_resolved_codec and downgrade 10-bit to 8-bit HEVC when Vulkan Video lacks Main10/P010"
    );

    // Next update via set_host_capabilities_and_gpu_name where Vulkan Video only supports H.264
    let caps_vk_h264_only = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    core.set_host_capabilities_and_gpu_name(caps_vk_h264_only, Some("Vulkan Test GPU".to_owned()));
    assert_eq!(
        core.current_vr_resolved_codec(),
        VideoCodecProfile::H264,
        "set_host_capabilities_and_gpu_name must re-sync vr_resolved_codec and downgrade to H.264"
    );

    // Verify real VulkanGpuContext profile-level queries stay consistent with resolve_supported_codec_profile
    if let Ok(ctx) = VulkanGpuContext::new_default() {
        let vk_list = ctx.vulkan_video_encode_codecs();
        assert_eq!(
            vk_list.contains(&VideoCodecCapability::H264),
            ctx.supports_vulkan_video_h264()
        );
        assert_eq!(
            vk_list.contains(&VideoCodecCapability::Hevc),
            ctx.supports_vulkan_video_h265()
        );
        assert_eq!(
            vk_list.contains(&VideoCodecCapability::Hevc10Bit),
            ctx.supports_vulkan_video_h265_10bit()
        );
        if ctx.supports_vulkan_video_h265_10bit() {
            assert_eq!(
                resolve_supported_codec_profile(&ctx, VideoCodecProfile::Hevc10Bit),
                Some(VideoCodecProfile::Hevc10Bit)
            );
        } else if ctx.supports_vulkan_video_h265() {
            assert_eq!(
                resolve_supported_codec_profile(&ctx, VideoCodecProfile::Hevc10Bit),
                Some(VideoCodecProfile::Hevc8Bit)
            );
        } else if ctx.supports_vulkan_video_h264() {
            assert_eq!(
                resolve_supported_codec_profile(&ctx, VideoCodecProfile::Hevc10Bit),
                Some(VideoCodecProfile::H264)
            );
        } else {
            assert_eq!(
                resolve_supported_codec_profile(&ctx, VideoCodecProfile::Hevc10Bit),
                None
            );
        }
    }

    // 2) P1-2: Failed OpenXrRuntimeSwitcher::switch_to must NEVER pollute saved_original
    let tmp = tempfile::tempdir().unwrap();
    let active_path = tmp.path().join("openxr/active_runtime.json");
    let pico_manifest = tmp.path().join("openxr/pico_manifest.json");
    let fake_pico_lib = tmp.path().join("openxr/libopenxr_pico.so");
    fs::create_dir_all(active_path.parent().unwrap()).unwrap();
    fs::write(&fake_pico_lib, b"ELF").unwrap();

    let mut switcher = OpenXrRuntimeSwitcher::new(
        active_path.clone(),
        pico_manifest.clone(),
        fake_pico_lib.clone(),
    );
    assert!(!switcher.can_rollback());

    // First call: switch_to(SteamXr) while active_runtime.json is absent & no SteamVR manifest -> fails
    assert!(switcher.switch_to(OpenXrRuntimeChoice::SteamXr).is_err());
    assert!(
        !switcher.can_rollback(),
        "failed switch_to(SteamXr) must not pollute saved_original"
    );
    assert!(!active_path.exists());

    // Failed switch_to(OpenXr) via validator must also NOT pollute saved_original
    let mut failing_switcher = OpenXrRuntimeSwitcher::new(
        active_path.clone(),
        pico_manifest.clone(),
        fake_pico_lib.clone(),
    )
    .with_validator(Box::new(FailingValidator));
    assert!(
        failing_switcher
            .switch_to(OpenXrRuntimeChoice::OpenXr)
            .is_err()
    );
    assert!(
        !failing_switcher.can_rollback(),
        "failed switch_to(OpenXr) must not pollute saved_original"
    );

    // Now an original SteamVR active_runtime.json appears; switch_to(OpenXr) succeeds and captures THAT real original
    let orig_steamvr_bytes =
        br#"{"file_format_version":"1.0.0","runtime":{"library_path":"/opt/steamvr.so"}}"#;
    fs::write(&active_path, orig_steamvr_bytes).unwrap();
    switcher.switch_to(OpenXrRuntimeChoice::OpenXr).unwrap();
    assert!(switcher.is_pico_currently_active());
    assert!(switcher.can_rollback());

    // Switching back to SteamXr restores the exact real original SteamVR bytes (not polluted Absent!)
    switcher.switch_to(OpenXrRuntimeChoice::SteamXr).unwrap();
    assert!(!switcher.is_pico_currently_active());
    assert_eq!(fs::read(&active_path).unwrap(), orig_steamvr_bytes);
}

#[test]
fn openxr_steamvr_auto_detect_relative_lib_path_and_can_rollback_accuracy() {
    use pico_agent::openxr_runtime::{
        detect_steamvr_openxr_manifest_from_roots, is_valid_steamvr_manifest_file,
    };

    let tmp = tempfile::tempdir().unwrap();

    // 1) Leftover uninstalled SteamVR directory without steamxr_linux64.json (or with missing vrclient.so) must NOT be detected
    let broken_steam_root = tmp.path().join("steam_broken");
    let broken_steamvr_dir = broken_steam_root.join("steamapps/common/SteamVR");
    fs::create_dir_all(broken_steamvr_dir.join("bin/linux64")).unwrap();
    fs::write(
        broken_steamvr_dir.join("bin/linux64/vrcompositor.real"),
        b"LEFTOVER",
    )
    .unwrap();
    assert_eq!(
        detect_steamvr_openxr_manifest_from_roots(std::slice::from_ref(&broken_steam_root)),
        None
    );

    let dangling_manifest = broken_steamvr_dir.join("steamxr_linux64.json");
    fs::write(
        &dangling_manifest,
        r#"{"file_format_version":"1.0.0","runtime":{"library_path":"bin/linux64/vrclient.so","name":"SteamVR"}}"#,
    )
    .unwrap();
    assert!(!is_valid_steamvr_manifest_file(&dangling_manifest));
    assert_eq!(
        detect_steamvr_openxr_manifest_from_roots(std::slice::from_ref(&broken_steam_root)),
        None
    );

    // 2) Secondary Steam library declared in libraryfolders.vdf with relative library_path ("bin/linux64/vrclient.so") IS detected
    let secondary_lib = tmp.path().join("mnt_games/SteamLibrary");
    let valid_steamvr_dir = secondary_lib.join("steamapps/common/SteamVR");
    let valid_vrclient_so = valid_steamvr_dir.join("bin/linux64/vrclient.so");
    fs::create_dir_all(valid_vrclient_so.parent().unwrap()).unwrap();
    fs::write(&valid_vrclient_so, b"ELF-VRCLIENT").unwrap();
    let valid_manifest = valid_steamvr_dir.join("steamxr_linux64.json");
    fs::write(
        &valid_manifest,
        r#"{"file_format_version":"1.0.0","runtime":{"library_path":"bin/linux64/vrclient.so","name":"SteamVR"}}"#,
    )
    .unwrap();
    assert!(is_valid_steamvr_manifest_file(&valid_manifest));

    let vdf = format!(
        "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n}}\n",
        broken_steam_root.display(),
        secondary_lib.display()
    );
    fs::write(
        broken_steam_root.join("steamapps/libraryfolders.vdf"),
        vdf.as_bytes(),
    )
    .unwrap();
    assert_eq!(
        detect_steamvr_openxr_manifest_from_roots(std::slice::from_ref(&broken_steam_root)),
        Some(valid_manifest.clone())
    );

    // 3) can_rollback() is false when active_runtime.json was Absent or already a self-symlink to pico_manifest, and no SteamVR exists
    let active_rt = tmp.path().join("cfg/openxr/1/active_runtime.json");
    let pico_manifest = tmp.path().join("cfg/pico-rs/openxr_pico_manifest.json");
    let fake_pico_so = tmp.path().join("cfg/pico-rs/libopenxr_pico.so");
    fs::create_dir_all(fake_pico_so.parent().unwrap()).unwrap();
    fs::write(&fake_pico_so, b"ELF-PICO").unwrap();

    let mut switcher_no_steam = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    );
    assert!(!switcher_no_steam.can_rollback());
    switcher_no_steam.set_system_openxr_runtime(true).unwrap();
    assert!(switcher_no_steam.is_pico_currently_active());
    assert!(
        !switcher_no_steam.can_rollback(),
        "saved_original == Absent without SteamVR must NOT claim can_rollback == true"
    );
    assert!(
        switcher_no_steam.set_system_openxr_runtime(false).is_err(),
        "switching to SteamVR without SteamVR or restorable original must fail cleanly without deleting active_runtime.json"
    );
    assert!(switcher_no_steam.is_pico_currently_active());

    // Restarting switcher when active_runtime.json is ALREADY symlinked to pico_manifest also reports can_rollback == false
    let mut restarted_no_steam = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    );
    assert!(restarted_no_steam.is_pico_currently_active());
    assert!(!restarted_no_steam.can_rollback());
    restarted_no_steam.set_system_openxr_runtime(true).unwrap();
    assert!(
        !restarted_no_steam.can_rollback(),
        "saved_original == Symlink(pico_manifest) without SteamVR must NOT claim can_rollback == true"
    );

    // If active_runtime.json was originally a regular file (not symlink) pointing to fake_pico_so,
    // switching to OpenXr and then attempting switch_to(SteamXr) without SteamVR must also reject cleanly!
    fs::remove_file(&active_rt).unwrap();
    let regular_pico_bytes = format!(
        r#"{{"file_format_version":"1.0.0","runtime":{{"name":"pico-rs","library_path":"{}"}}}}"#,
        fake_pico_so.display()
    );
    fs::write(&active_rt, regular_pico_bytes.as_bytes()).unwrap();
    let mut regular_pico_switcher = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    );
    assert!(regular_pico_switcher.is_pico_currently_active());
    assert!(!regular_pico_switcher.can_rollback());
    regular_pico_switcher
        .switch_to(OpenXrRuntimeChoice::OpenXr)
        .unwrap();
    assert!(!regular_pico_switcher.can_rollback());
    assert!(
        regular_pico_switcher
            .switch_to(OpenXrRuntimeChoice::SteamXr)
            .is_err(),
        "saved_original == RegularFile(pico_library_path) without SteamVR must NOT pretend switch_to(SteamXr) succeeded"
    );
    assert!(regular_pico_switcher.is_pico_currently_active());

    // 4) With detected valid SteamVR manifest (using relative library_path), can_rollback == true and switching to SteamVR & back succeeds!
    let mut switcher_with_steam =
        OpenXrRuntimeSwitcher::new(active_rt.clone(), pico_manifest, fake_pico_so)
            .with_steamvr_manifest(Some(valid_manifest.clone()));
    assert!(switcher_with_steam.can_rollback());
    switcher_with_steam
        .set_system_openxr_runtime(false)
        .expect("switching to SteamVR with relative library_path must succeed");
    assert!(!switcher_with_steam.is_pico_currently_active());
    assert_eq!(fs::read_link(&active_rt).unwrap(), valid_manifest);
    switcher_with_steam
        .set_system_openxr_runtime(true)
        .expect("switching back to PICO XR must succeed");
    assert!(switcher_with_steam.is_pico_currently_active());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_reconciles_unpersisted_openxr_from_disk_while_preserving_persisted_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_pico_so = tmp.path().join("libopenxr_pico.so");
    fs::write(&fake_pico_so, b"ELF-PICO").unwrap();
    let active_rt = tmp.path().join("openxr/1/active_runtime.json");
    let pico_manifest = tmp.path().join("pico-rs/openxr_pico_manifest.json");
    let cfg_file = tmp.path().join("pico-rs/agent_config.json");

    // 预先在磁盘创建已激活的 PICO OpenXR 清单与 active_runtime.json 软链，但 agent_config.json 尚未落盘
    let mut pre_switcher = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    );
    pre_switcher.set_system_openxr_runtime(true).unwrap();
    assert!(!cfg_file.exists());

    // 1) agent_config.json 未落盘时启动 pico-agent：自动按磁盘真实激活态将初始 game_runtime 对齐为 OpenXr
    let mut cfg1 = test_runtime_config(&tmp);
    cfg1.config_file_path = Some(cfg_file.clone());
    cfg1.host_capabilities_override = Some(pico_ipc::control::HostCapabilities::default());
    cfg1.shm_name = format!("pico-oxr-sync1-{}", std::process::id());
    cfg1.openxr_switcher = Some(OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    ));
    let agent1 = start_agent_runtime(cfg1).await.unwrap();
    {
        let snap = agent1.state_rx.borrow().clone();
        assert!(snap.openxr_runtime.is_pico_active);
        assert_eq!(snap.openxr_runtime.preferred_runtime, None);
        assert_eq!(
            snap.openxr_runtime.effective_active_or_preferred(),
            Some(OpenXrRuntimeChoice::OpenXr),
            "unpersisted agent_config.json with active openxr_pico_manifest.json on disk must dynamically derive Some(OpenXr)"
        );
    }
    agent1.shutdown().await;
    assert!(
        !cfg_file.exists(),
        "read-only startup reconciliation must not gratuitously create agent_config.json without user mutation"
    );

    // 2) agent_config.json 已落盘保存 preferred_runtime = Some(OpenXr)，随后外部程序删除/改写了 active_runtime.json：
    //    重启后保留用户已落盘的 OpenXr 偏好并如实上报 is_pico_active = false，供诊断卡片暴露异常不一致重写修复入口
    let mut persisted_store =
        pico_agent::daemon_core::HostConfigStore::load_or_default(cfg_file.clone()).unwrap();
    persisted_store.set_openxr_preferred_runtime(Some(OpenXrRuntimeChoice::OpenXr));
    persisted_store.save_atomic().unwrap();
    assert!(cfg_file.exists());
    fs::remove_file(&active_rt).unwrap();

    let mut cfg2 = test_runtime_config(&tmp);
    cfg2.config_file_path = Some(cfg_file.clone());
    cfg2.host_capabilities_override = Some(pico_ipc::control::HostCapabilities::default());
    cfg2.shm_name = format!("pico-oxr-sync2-{}", std::process::id());
    cfg2.openxr_switcher = Some(OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    ));
    let agent2 = start_agent_runtime(cfg2).await.unwrap();
    {
        let snap = agent2.state_rx.borrow().clone();
        assert!(!snap.openxr_runtime.is_pico_active);
        assert_eq!(
            snap.openxr_runtime.preferred_runtime,
            Some(OpenXrRuntimeChoice::OpenXr),
            "persisted preferred_runtime = Some(OpenXr) must be preserved when external program removes active_runtime.json"
        );
    }

    // 通过 gui.sock 发送 SetSystemOpenXrRuntime { activate_pico: true }（重新写入修复）后，磁盘与配置恢复一致
    let mut gui_sock = tokio::net::UnixStream::connect(agent2.runtime_paths.gui_socket())
        .await
        .unwrap();
    write_control_frame(
        &mut gui_sock,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }),
    )
    .await
    .unwrap();
    let _ack: ControlServerMessage = read_control_frame(&mut gui_sock).await.unwrap();

    write_control_frame(
        &mut gui_sock,
        &ControlClientMessage::Request {
            request_id: 77,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: true,
            },
        },
    )
    .await
    .unwrap();
    loop {
        match read_control_frame::<_, ControlServerMessage>(&mut gui_sock)
            .await
            .unwrap()
        {
            ControlServerMessage::Response {
                request_id: 77,
                result,
            } => {
                result.unwrap();
                break;
            }
            _ => continue,
        }
    }
    {
        let snap = agent2.state_rx.borrow().clone();
        assert!(snap.openxr_runtime.is_pico_active);
        assert_eq!(
            snap.openxr_runtime.preferred_runtime,
            Some(OpenXrRuntimeChoice::OpenXr)
        );
    }
    agent2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steamvr_installed_unconfigured_vs_persisted_and_live_external_disk_polling() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_pico_so = tmp.path().join("libopenxr_pico.so");
    fs::write(&fake_pico_so, b"ELF-PICO").unwrap();
    let fake_steam_so = tmp.path().join("steamvr/bin/linux64/vrclient.so");
    fs::create_dir_all(fake_steam_so.parent().unwrap()).unwrap();
    fs::write(&fake_steam_so, b"ELF-STEAMVR").unwrap();
    let steam_manifest = tmp.path().join("steamvr/steamxr_linux64.json");
    fs::write(
        &steam_manifest,
        r#"{"file_format_version":"1.0.0","runtime":{"name":"SteamVR","library_path":"./bin/linux64/vrclient.so"}}"#,
    )
    .unwrap();
    let fake_monado_so = tmp.path().join("monado/libmonado.so");
    fs::create_dir_all(fake_monado_so.parent().unwrap()).unwrap();
    fs::write(&fake_monado_so, b"ELF-MONADO").unwrap();
    let monado_manifest = tmp.path().join("monado/openxr_monado.json");
    fs::write(
        &monado_manifest,
        format!(
            r#"{{"file_format_version":"1.0.0","runtime":{{"name":"Monado","library_path":"{}"}}}}"#,
            fake_monado_so.display()
        ),
    )
    .unwrap();

    let active_rt = tmp.path().join("openxr/1/active_runtime.json");
    let pico_manifest = tmp.path().join("pico-rs/openxr_pico_manifest.json");
    let cfg_file = tmp.path().join("pico-rs/agent_config.json");

    // 1) 旧版 agent_config.json 兼容推断：不含 openxr_preferred_runtime 字段时，
    //    - 未显式配置且默认 SteamXr -> None；
    //    - 旧 openxr_runtime_configured == true 且 SteamXr -> Some(SteamXr)；
    //    - 旧 streaming.game_runtime == "openxr" -> Some(OpenXr)。
    {
        let mut legacy = pico_agent::daemon_core::HostConfigStore::default();
        legacy.set_config_path(Some(cfg_file.clone()));
        legacy.save_atomic().unwrap();
        let mut raw_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg_file).unwrap()).unwrap();
        raw_json
            .as_object_mut()
            .unwrap()
            .remove("openxr_preferred_runtime");
        raw_json["streaming"]["game_runtime"] = serde_json::Value::String("steamxr".to_owned());
        fs::write(&cfg_file, serde_json::to_vec_pretty(&raw_json).unwrap()).unwrap();

        let loaded_default =
            pico_agent::daemon_core::HostConfigStore::load_or_default(cfg_file.clone()).unwrap();
        assert!(loaded_default.loaded_from_disk());
        assert_eq!(
            loaded_default.openxr_preferred_runtime(),
            None,
            "legacy agent_config.json with default SteamXr must remain None"
        );

        raw_json["openxr_runtime_configured"] = serde_json::Value::Bool(true);
        fs::write(&cfg_file, serde_json::to_vec_pretty(&raw_json).unwrap()).unwrap();
        let loaded_steam =
            pico_agent::daemon_core::HostConfigStore::load_or_default(cfg_file.clone()).unwrap();
        assert_eq!(
            loaded_steam.openxr_preferred_runtime(),
            Some(OpenXrRuntimeChoice::SteamXr)
        );

        raw_json
            .as_object_mut()
            .unwrap()
            .remove("openxr_runtime_configured");
        raw_json["streaming"]["game_runtime"] = serde_json::Value::String("openxr".to_owned());
        fs::write(&cfg_file, serde_json::to_vec_pretty(&raw_json).unwrap()).unwrap();
        let loaded_pico =
            pico_agent::daemon_core::HostConfigStore::load_or_default(cfg_file.clone()).unwrap();
        assert_eq!(
            loaded_pico.openxr_preferred_runtime(),
            Some(OpenXrRuntimeChoice::OpenXr)
        );
        fs::remove_file(&cfg_file).unwrap();
    }

    // 2) 本机已安装 SteamVR（can_rollback == true），但初始 active_runtime.json 指向第三方 Monado：
    //    仅修改语言/连接策略/画质落盘不会把 is_runtime_configured 置为 true；
    //    随后发送 SetSystemOpenXrRuntime { activate_pico: false } 可写入指向 SteamVR 并置 is_runtime_configured = true
    fs::create_dir_all(active_rt.parent().unwrap()).unwrap();
    unix_fs::symlink(&monado_manifest, &active_rt).unwrap();

    let mut cfg = test_runtime_config(&tmp);
    cfg.config_file_path = Some(cfg_file.clone());
    cfg.host_capabilities_override = Some(pico_ipc::control::HostCapabilities::default());
    cfg.shm_name = format!("pico-oxr-live-poll-{}", std::process::id());
    cfg.clipboard_poll_interval = Duration::from_millis(35);
    cfg.openxr_switcher = Some(
        OpenXrRuntimeSwitcher::new(
            active_rt.clone(),
            pico_manifest.clone(),
            fake_pico_so.clone(),
        )
        .with_steamvr_manifest(Some(steam_manifest.clone())),
    );
    let agent = start_agent_runtime(cfg).await.unwrap();

    let mut gui_sock = tokio::net::UnixStream::connect(agent.runtime_paths.gui_socket())
        .await
        .unwrap();
    write_control_frame(
        &mut gui_sock,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }),
    )
    .await
    .unwrap();
    let ack = match read_control_frame::<_, ControlServerMessage>(&mut gui_sock)
        .await
        .unwrap()
    {
        ControlServerMessage::HandshakeAck(ack) => ack,
        other => panic!("expected HandshakeAck, got {other:?}"),
    };
    assert!(ack.initial_state.openxr_runtime.can_rollback);
    assert!(!ack.initial_state.openxr_runtime.is_pico_active);
    assert!(
        !ack.initial_state.openxr_runtime.is_steamvr_active,
        "3rd-party Monado manifest must not be reported as SteamVR active"
    );
    assert_eq!(ack.initial_state.openxr_runtime.preferred_runtime, None);

    async fn send_req_and_wait_snap(
        gui_sock: &mut tokio::net::UnixStream,
        req_id: u64,
        command: ControlCommand,
    ) -> pico_ipc::control::DaemonStateView {
        let req = ControlClientMessage::Request {
            request_id: req_id,
            command,
        };
        write_control_frame(gui_sock, &req).await.unwrap();
        let mut latest_snap = None;
        let mut got_resp = false;
        while !(got_resp && latest_snap.is_some()) {
            match read_control_frame::<_, ControlServerMessage>(gui_sock)
                .await
                .unwrap()
            {
                ControlServerMessage::Response { request_id, result } if request_id == req_id => {
                    result.unwrap();
                    got_resp = true;
                }
                ControlServerMessage::StateSnapshot(snap) => {
                    latest_snap = Some(*snap);
                }
                _ => {}
            }
        }
        latest_snap.unwrap()
    }

    // 仅修改 UI 语言与非运行时画质参数落盘：preferred_runtime 仍为 None
    let snap_after_lang = send_req_and_wait_snap(
        &mut gui_sock,
        1,
        ControlCommand::SetUiLanguage(pico_ipc::control::UiLanguagePreference::En),
    )
    .await;
    assert_eq!(snap_after_lang.openxr_runtime.preferred_runtime, None);
    let mut updated_streaming = snap_after_lang.streaming_settings.clone();
    updated_streaming.game_sharpen_pct = 45;
    let snap_after_sharpen = send_req_and_wait_snap(
        &mut gui_sock,
        2,
        ControlCommand::UpdateStreamingSettings(updated_streaming),
    )
    .await;
    assert!(cfg_file.exists());
    assert_eq!(
        snap_after_sharpen.openxr_runtime.preferred_runtime, None,
        "saving unrelated language or streaming settings must keep preferred_runtime == None"
    );

    // 用户显式选择 SteamVR：将 active_runtime.json 写入指向 steamxr_linux64.json 并标记 preferred_runtime = Some(SteamXr)
    let snap_after_steam = send_req_and_wait_snap(
        &mut gui_sock,
        3,
        ControlCommand::SetSystemOpenXrRuntime {
            activate_pico: false,
        },
    )
    .await;
    assert!(snap_after_steam.openxr_runtime.is_steamvr_active);
    assert!(!snap_after_steam.openxr_runtime.is_pico_active);
    assert_eq!(
        snap_after_steam.openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    assert_eq!(fs::read_link(&active_rt).unwrap(), steam_manifest);

    // 无磁盘变化时等待多个轮询周期：revision 保持稳定不空转递增
    let stable_rev = agent.state_rx.borrow().revision;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        agent.state_rx.borrow().revision,
        stable_rev,
        "periodic OpenXR disk polling must not increment revision when disk state is unchanged"
    );

    // 3) 在线期间外部删除 active_runtime.json：无需任何命令触发，自动向已连接 gui.sock 推送新 StateSnapshot
    fs::remove_file(&active_rt).unwrap();
    let pushed_after_delete = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ControlServerMessage::StateSnapshot(snap) =
                read_control_frame::<_, ControlServerMessage>(&mut gui_sock)
                    .await
                    .unwrap()
                && !snap.openxr_runtime.is_steamvr_active
                && snap.openxr_runtime.active_manifest_path.is_none()
            {
                return *snap;
            }
        }
    })
    .await
    .expect(
        "external deletion of active_runtime.json must automatically push updated StateSnapshot",
    );
    assert_eq!(
        pushed_after_delete.openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::SteamXr)
    );

    // 4) 切换到 PICO XR 后，外部直接删除目标清单 openxr_pico_manifest.json 留下悬空软链：
    //    is_pico_currently_active() 立即变为 false、active_manifest_path 变为 None，并自动向 GUI 推送新快照
    let snap_pico = send_req_and_wait_snap(
        &mut gui_sock,
        4,
        ControlCommand::SetSystemOpenXrRuntime {
            activate_pico: true,
        },
    )
    .await;
    assert!(snap_pico.openxr_runtime.is_pico_active);
    assert!(pico_manifest.is_file());

    fs::remove_file(&pico_manifest).unwrap();
    assert!(
        fs::symlink_metadata(&active_rt).is_ok(),
        "dangling symlink active_runtime.json still exists on disk"
    );
    let pushed_dangling = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ControlServerMessage::StateSnapshot(snap) =
                read_control_frame::<_, ControlServerMessage>(&mut gui_sock)
                    .await
                    .unwrap()
                && !snap.openxr_runtime.is_pico_active
            {
                return *snap;
            }
        }
    })
    .await
    .expect(
        "dangling symlink after manifest deletion must automatically push updated StateSnapshot",
    );
    assert!(!pushed_dangling.openxr_runtime.is_pico_active);
    assert!(
        pushed_dangling
            .openxr_runtime
            .active_manifest_path
            .is_none(),
        "dangling symlink must not report stale target manifest path as active"
    );

    agent.shutdown().await;
}

#[test]
fn shutdown_agent_with_active_openxr_client_exits_runtime_and_releases_agent_lock_for_immediate_restart()
 {
    use pico_ipc::runtime_dir::SingleInstanceLock;

    let tmp = tempfile::tempdir().unwrap();
    let cfg1 = test_runtime_config(&tmp);
    let paths = cfg1.runtime_paths.clone();
    paths.ensure_secure_dir().unwrap();

    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (exited_tx, exited_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let paths_for_daemon1 = paths.clone();

    // 完整复刻 main.rs 生命周期：先持 SingleInstanceLock，再建独立 multi-thread Runtime，
    // 收到 ShutdownAgent 后在 drop(rt) 完成后才释放 _instance_lock。
    let daemon1_thread = std::thread::spawn(move || {
        let _instance_lock = SingleInstanceLock::acquire(&paths_for_daemon1.agent_lock())
            .expect("首次启动必须成功获取 agent.lock");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let mut handle = start_agent_runtime(cfg1).await.unwrap();
            let _ = ready_tx.send(());
            handle.wait_stopped().await;
            handle.shutdown().await;
        });
        // 故意走普通 drop(rt)，验证 spawn_openxr_ipc_server 主动 shutdown(Shutdown::Both)
        // 已立即唤醒阻塞读线程退出，不依赖超时强退
        drop(rt);
        drop(_instance_lock);
        let _ = exited_tx.send(());
    });

    ready_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("daemon #1 应在 3 秒内就绪");

    // 1) 连入 1 条活跃 OpenXR 主连接 + 1 条附加池连接并创建会话，保持两端流打开且空闲（服务端线程阻塞在 recv_render_request）
    let oxr_stream_primary = StdUnixStream::connect(paths.openxr_socket()).unwrap();
    oxr_stream_primary
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut oxr_primary = RenderIpcClient::new(oxr_stream_primary);
    let (hs_ok, _shm_fds) = oxr_primary
        .call(
            &RenderHandshakeRequest {
                client_version: IpcVersion::CURRENT,
                application_name: "qa-stop-restart-probe".to_owned(),
                attach_client_token: None,
            },
            &[],
        )
        .unwrap();
    let token = hs_ok.client_token.expect("primary handshake token");

    let oxr_stream_attached = StdUnixStream::connect(paths.openxr_socket()).unwrap();
    oxr_stream_attached
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut oxr_attached = RenderIpcClient::new(oxr_stream_attached);
    let _ = oxr_attached
        .call(
            &RenderHandshakeRequest {
                client_version: IpcVersion::CURRENT,
                application_name: "qa-stop-restart-probe".to_owned(),
                attach_client_token: Some(token),
            },
            &[],
        )
        .unwrap();

    let (sess_ok, _) = oxr_primary
        .call(
            &CreateSessionRequest {
                vulkan_device_uuid: [0u8; 16],
            },
            &[],
        )
        .unwrap();
    assert!(sess_ok.session_id > 0);

    // 2) 通过 gui.sock 校验 openxr_active_sessions == 1，随后发送 ControlCommand::ShutdownAgent（对应「确认停止后台」）
    let driver_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    driver_rt.block_on(async {
        let mut gui = UnixStream::connect(paths.gui_socket()).await.unwrap();
        write_control_frame(
            &mut gui,
            &ControlClientMessage::Handshake(ControlHandshake {
                client_version: IpcVersion::CURRENT,
                initial_log_level: DiagnosticLogLevel::Warn,
            }),
        )
        .await
        .unwrap();
        match read_control_frame::<_, ControlServerMessage>(&mut gui)
            .await
            .unwrap()
        {
            ControlServerMessage::HandshakeAck(ack) => {
                assert_eq!(ack.initial_state.openxr_active_sessions, 1);
            }
            other => panic!("expected HandshakeAck, got {other:?}"),
        }

        write_control_frame(
            &mut gui,
            &ControlClientMessage::Request {
                request_id: 1,
                command: ControlCommand::ShutdownAgent,
            },
        )
        .await
        .unwrap();

        loop {
            if let ControlServerMessage::Response { request_id, result } =
                read_control_frame::<_, ControlServerMessage>(&mut gui)
                    .await
                    .unwrap()
                && request_id == 1
            {
                result.expect("ShutdownAgent 应返回 Ok");
                break;
            }
        }
    });

    // 3) 即使客户端仍持有 oxr_primary / oxr_attached 未主动关闭，daemon #1 也必须在 1.5s 内完成 drop(rt) 并释放 agent.lock
    exited_rx
        .recv_timeout(Duration::from_millis(1500))
        .expect("存在活跃 OpenXR 连接时停止后台绝不可卡在 Runtime::drop 锁死 agent.lock");
    daemon1_thread.join().unwrap();

    // 客户端已有连接应已被服务端 shutdown(Shutdown::Both) 断开
    let post_stop_call = oxr_primary.call(
        &WaitFrameRequest {
            session_id: sess_ok.session_id,
        },
        &[],
    );
    assert!(
        post_stop_call.is_err(),
        "停服后旧 OpenXR 客户端连接应已被立即断开"
    );
    drop(oxr_primary);
    drop(oxr_attached);

    // 4) 立即在同一 PICO_RUNTIME_DIR 上重启第 2 个实例（对应点击「启动后台」）：必须成功获取 agent.lock 并正常握手
    let mut cfg2 = test_runtime_config(&tmp);
    cfg2.shm_name = format!("pico-subsys-restart-{}", std::process::id());
    let lock2 = SingleInstanceLock::acquire(&paths.agent_lock())
        .expect("停止后台后立即重启必须能获取已释放的 agent.lock");
    driver_rt.block_on(async {
        let agent2 = start_agent_runtime(cfg2).await.unwrap();
        let mut gui2 = UnixStream::connect(paths.gui_socket()).await.unwrap();
        write_control_frame(
            &mut gui2,
            &ControlClientMessage::Handshake(ControlHandshake {
                client_version: IpcVersion::CURRENT,
                initial_log_level: DiagnosticLogLevel::Warn,
            }),
        )
        .await
        .unwrap();
        match read_control_frame::<_, ControlServerMessage>(&mut gui2)
            .await
            .unwrap()
        {
            ControlServerMessage::HandshakeAck(ack) => {
                assert_eq!(ack.initial_state.openxr_active_sessions, 0);
            }
            other => panic!("expected HandshakeAck after restart, got {other:?}"),
        }
        agent2.shutdown().await;
    });
    drop(lock2);
}

#[test]
fn openxr_xrizer_openvrpaths_auto_backup_switch_restore_and_rollback() {
    use pico_agent::openxr_runtime::{
        detect_xrizer_dir_from_candidates, is_valid_xrizer_dir, openvr_backup_path,
    };

    #[derive(Debug)]
    struct AlwaysFailValidator;
    impl OpenXrSwitchValidator for AlwaysFailValidator {
        fn validate_after_write(
            &self,
            _active_runtime_path: &Path,
            _expected_library_path: &Path,
        ) -> Result<(), OpenXrSwitchError> {
            Err(OpenXrSwitchError::Validation(
                "injected validator failure".to_owned(),
            ))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let active_rt = tmp.path().join("cfg/openxr/1/active_runtime.json");
    let pico_manifest = tmp.path().join("cfg/pico-rs/openxr_pico_manifest.json");
    let openvr_paths = tmp.path().join("cfg/openvr/openvrpaths.vrpath");
    let openvr_backup = openvr_backup_path(&openvr_paths);

    let fake_pico_so = tmp.path().join("bin/libopenxr_pico.so");
    fs::create_dir_all(fake_pico_so.parent().unwrap()).unwrap();
    fs::write(&fake_pico_so, b"ELF-PICO").unwrap();

    let steamvr_dir = tmp.path().join("steam/steamapps/common/SteamVR");
    let steamvr_so = steamvr_dir.join("bin/linux64/vrclient.so");
    fs::create_dir_all(steamvr_so.parent().unwrap()).unwrap();
    fs::write(&steamvr_so, b"ELF-STEAMVR").unwrap();
    let steam_manifest = steamvr_dir.join("steamxr_linux64.json");
    fs::write(
        &steam_manifest,
        r#"{"file_format_version":"1.0.0","runtime":{"name":"SteamVR","library_path":"./bin/linux64/vrclient.so"}}"#,
    )
    .unwrap();

    // 1) 探测 xrizer：空目录或缺少 vrclient.so 的残留目录不得被误判为有效 xrizer
    let broken_xrizer = tmp.path().join("opt/xrizer-broken");
    fs::create_dir_all(broken_xrizer.join("bin/linux64")).unwrap();
    assert!(!is_valid_xrizer_dir(&broken_xrizer));

    let valid_xrizer = tmp.path().join("opt/xrizer");
    fs::create_dir_all(valid_xrizer.join("bin/linux64")).unwrap();
    fs::write(valid_xrizer.join("bin/linux64/vrclient.so"), b"ELF-XRIZER").unwrap();
    assert!(is_valid_xrizer_dir(&valid_xrizer));
    assert_eq!(
        detect_xrizer_dir_from_candidates(&[broken_xrizer.clone(), valid_xrizer.clone()]),
        Some(valid_xrizer.clone())
    );

    // 2) 预先写入带 external_drivers/config/log 的原始 SteamVR openvrpaths.vrpath
    fs::create_dir_all(openvr_paths.parent().unwrap()).unwrap();
    let orig_vrpath_bytes = format!(
        "{{\n  \"config\": [\"/tmp/steam/config\"],\n  \"external_drivers\": [\"/usr/lib/steamvr/alvr/\"],\n  \"jsonid\": \"vrpathreg\",\n  \"log\": [\"/tmp/steam/logs\"],\n  \"runtime\": [\"{}\"],\n  \"version\": 1\n}}\n",
        steamvr_dir.display()
    )
    .into_bytes();
    fs::write(&openvr_paths, &orig_vrpath_bytes).unwrap();

    // 3) 激活 PICO XR：自动备份原始 openvrpaths.vrpath 至 .pico-rs-backup 并写入指向 xrizer
    let mut switcher = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(valid_xrizer.clone()));

    let before_view = switcher.activation_view(None, None);
    assert_eq!(
        before_view.xrizer_detected_path.as_deref(),
        Some(valid_xrizer.to_string_lossy().as_ref())
    );
    assert!(!before_view.is_xrizer_active);
    assert_eq!(
        before_view.openvr_active_runtime_path.as_deref(),
        Some(steamvr_dir.to_string_lossy().as_ref())
    );

    switcher.set_system_openxr_runtime(true).unwrap();
    assert!(switcher.is_pico_currently_active());
    assert!(switcher.is_xrizer_currently_active());
    assert!(openvr_backup.is_file());
    assert_eq!(fs::read(&openvr_backup).unwrap(), orig_vrpath_bytes);

    let parsed_vrpath: serde_json::Value =
        serde_json::from_slice(&fs::read(&openvr_paths).unwrap()).unwrap();
    assert_eq!(parsed_vrpath["version"], 1);
    assert_eq!(
        parsed_vrpath["runtime"][0].as_str(),
        Some(valid_xrizer.to_string_lossy().as_ref())
    );
    let active_view = switcher.activation_view(None, Some(OpenXrRuntimeChoice::OpenXr));
    assert!(active_view.is_pico_active);
    assert!(active_view.is_xrizer_active);
    assert_eq!(
        active_view.openvr_active_runtime_path.as_deref(),
        Some(valid_xrizer.to_string_lossy().as_ref())
    );

    // 重复激活 PICO XR 绝不能覆盖原始 .pico-rs-backup
    switcher.set_system_openxr_runtime(true).unwrap();
    assert_eq!(fs::read(&openvr_backup).unwrap(), orig_vrpath_bytes);

    // 4) 模拟 pico-agent 重启（无内存备份），切回外部 SteamVR：同步还原 active_runtime.json 与 openvrpaths.vrpath，并清理 .pico-rs-backup
    let mut restarted = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(valid_xrizer.clone()));
    assert!(restarted.is_pico_currently_active());
    assert!(restarted.is_xrizer_currently_active());

    restarted.set_system_openxr_runtime(false).unwrap();
    assert!(!restarted.is_pico_currently_active());
    assert!(restarted.is_steamvr_currently_active());
    assert!(!restarted.is_xrizer_currently_active());
    assert_eq!(fs::read(&openvr_paths).unwrap(), orig_vrpath_bytes);
    assert!(
        !openvr_backup.exists(),
        "切回外部 SteamVR 还原后应同步清理 openvrpaths.vrpath.pico-rs-backup"
    );

    // 5) 写后校验失败时：active_runtime.json、openvrpaths.vrpath 与 .pico-rs-backup 必须完整事务回滚
    let mut failing = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(valid_xrizer.clone()))
    .with_validator(Box::new(AlwaysFailValidator));
    assert!(failing.set_system_openxr_runtime(true).is_err());
    assert!(failing.is_steamvr_currently_active());
    assert_eq!(fs::read(&openvr_paths).unwrap(), orig_vrpath_bytes);
    assert!(!openvr_backup.exists());

    // 6) 原先无 openvrpaths.vrpath 时：激活 PICO XR 写入 xrizer，重启后切回外部 SteamVR 安全移除该文件
    fs::remove_file(&openvr_paths).unwrap();
    let mut fresh = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(valid_xrizer.clone()));
    fresh.set_system_openxr_runtime(true).unwrap();
    assert!(fresh.is_xrizer_currently_active());
    assert!(!openvr_backup.exists());

    let mut fresh_restarted = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(valid_xrizer));
    fresh_restarted.set_system_openxr_runtime(false).unwrap();
    assert!(
        !openvr_paths.exists(),
        "激活前原本不存在 openvrpaths.vrpath 时，切回外部 SteamVR 应安全移除指向 xrizer 的配置"
    );

    // 7) 本机未安装 xrizer（xrizer_dir = None）：不影响 PICO XR OpenXR 激活，不动原有 openvrpaths.vrpath，且诊断如实上报
    fs::write(&openvr_paths, &orig_vrpath_bytes).unwrap();
    let mut no_xrizer = OpenXrRuntimeSwitcher::new(active_rt, pico_manifest, fake_pico_so)
        .with_steamvr_manifest(Some(steam_manifest))
        .with_openvr_paths_file(Some(openvr_paths.clone()))
        .with_xrizer_dir(None);
    no_xrizer.set_system_openxr_runtime(true).unwrap();
    assert!(no_xrizer.is_pico_currently_active());
    assert!(!no_xrizer.is_xrizer_currently_active());
    assert_eq!(fs::read(&openvr_paths).unwrap(), orig_vrpath_bytes);
    assert!(!openvr_backup.exists());

    let no_xrizer_view = no_xrizer.activation_view(None, Some(OpenXrRuntimeChoice::OpenXr));
    assert!(no_xrizer_view.is_pico_active);
    assert_eq!(no_xrizer_view.xrizer_detected_path, None);
    assert!(!no_xrizer_view.is_xrizer_active);
    assert_eq!(
        no_xrizer_view.openvr_active_runtime_path.as_deref(),
        Some(steamvr_dir.to_string_lossy().as_ref())
    );
    assert!(!no_xrizer_view.has_pending_openvr_restore);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_openxr_socket_lock_protects_active_instance_from_secondary_agent() {
    use pico_ipc::render::{RenderHandshakeRequest, RenderIpcClient};
    use std::os::unix::net::UnixStream as StdUnixStream;

    let tmp = tempfile::tempdir().unwrap();
    let run1_dir = tmp.path().join("run1");
    let run2_dir = tmp.path().join("run2");
    let shared_state_paths = RuntimePaths::from_dir(tmp.path().join("shared-state/pico-rs"));

    let mut cfg1 = test_runtime_config(&tmp);
    cfg1.runtime_paths = RuntimePaths::from_dir(run1_dir);
    cfg1.openxr_state_paths = Some(shared_state_paths.clone());
    cfg1.config_file_path = Some(tmp.path().join("cfg1.json"));
    cfg1.host_capabilities_override = Some(pico_ipc::control::HostCapabilities::default());
    cfg1.shm_name = format!("pico-state-lock-1-{}", std::process::id());
    let agent1 = start_agent_runtime(cfg1).await.unwrap();
    assert_eq!(
        agent1.openxr_state_socket.as_deref(),
        Some(shared_state_paths.openxr_socket().as_path())
    );
    assert!(shared_state_paths.openxr_socket().exists());

    // 启动指向同一 state 目录的第二个隔离实例：因 openxr_state.lock 已被 agent1 持有，
    // agent2 必须降级仅监听主 socket，绝不能 unlink/覆盖 agent1 的 state openxr.sock
    let mut cfg2 = test_runtime_config(&tmp);
    cfg2.runtime_paths = RuntimePaths::from_dir(run2_dir);
    cfg2.openxr_state_paths = Some(shared_state_paths.clone());
    cfg2.config_file_path = Some(tmp.path().join("cfg2.json"));
    cfg2.host_capabilities_override = Some(pico_ipc::control::HostCapabilities::default());
    cfg2.shm_name = format!("pico-state-lock-2-{}", std::process::id());
    let agent2 = start_agent_runtime(cfg2).await.unwrap();
    assert_eq!(
        agent2.openxr_state_socket, None,
        "已有活跃实例持有 openxr_state.lock 时，次级实例不得抢占 state openxr.sock"
    );

    // agent2 停服后，agent1 的 state openxr.sock 必须完好无损并仍可正常完成 OpenXR 握手
    agent2.shutdown().await;
    assert!(
        shared_state_paths.openxr_socket().exists(),
        "次级实例退出绝不能删除活跃主实例正在监听的 state openxr.sock"
    );
    let state_sock_path = shared_state_paths.openxr_socket();
    let hs_ok = tokio::task::spawn_blocking(move || {
        let stream =
            StdUnixStream::connect(&state_sock_path).expect("state openxr.sock 必须仍可达");
        let mut client = RenderIpcClient::new(stream);
        let (ok, fds) = client
            .call(
                &RenderHandshakeRequest {
                    client_version: IpcVersion::CURRENT,
                    application_name: "state-lock-guard-test".to_owned(),
                    attach_client_token: None,
                },
                &[],
            )
            .expect("活跃实例 state openxr.sock 握手必须成功");
        assert_eq!(fds.len(), 1);
        ok.runtime_name
    })
    .await
    .unwrap();
    assert!(!hs_ok.is_empty());

    // agent1 停服后释放锁并清理 state openxr.sock
    agent1.shutdown().await;
    assert!(!shared_state_paths.openxr_socket().exists());
}

#[test]
fn openxr_xrizer_dynamic_redetect_migration_uninstall_and_ch1_sync() {
    use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
    use pico_agent::daemon_core::DaemonCore;
    use pico_agent::openxr_runtime::{
        ENV_XRIZER_PATH, openvr_backup_path, openvr_takeover_state_path,
    };
    use pico_agent::protocol_session::TransportInboundEvent;
    use pico_ipc::shm::TrackingShmWriter;
    use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, encode_ch1_mux_frame};
    use pico_protocol::messages::ChangeConfigEvent;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let active_rt = tmp.path().join("cfg/openxr/1/active_runtime.json");
    let pico_manifest = tmp.path().join("cfg/pico-rs/openxr_pico_manifest.json");
    let openvr_paths = tmp.path().join("cfg/openvr/openvrpaths.vrpath");
    let openvr_backup = openvr_backup_path(&openvr_paths);
    let takeover_state = openvr_takeover_state_path(&pico_manifest);

    let fake_pico_so = tmp.path().join("bin/libopenxr_pico.so");
    fs::create_dir_all(fake_pico_so.parent().unwrap()).unwrap();
    fs::write(&fake_pico_so, b"ELF-PICO").unwrap();

    let steamvr_dir = tmp.path().join("steam/steamapps/common/SteamVR");
    let steamvr_so = steamvr_dir.join("bin/linux64/vrclient.so");
    fs::create_dir_all(steamvr_so.parent().unwrap()).unwrap();
    fs::write(&steamvr_so, b"ELF-STEAMVR").unwrap();
    let steam_manifest = steamvr_dir.join("steamxr_linux64.json");
    fs::write(
        &steam_manifest,
        r#"{"file_format_version":"1.0.0","runtime":{"name":"SteamVR","library_path":"./bin/linux64/vrclient.so"}}"#,
    )
    .unwrap();

    // 1) 运行期动态探测 xrizer：启动时目录不存在 -> 运行期安装后无需重启 switcher 即可感知并接管
    let dyn_xrizer = tmp.path().join("dynamic-xrizer");
    let prev_env = std::env::var_os(ENV_XRIZER_PATH);
    // SAFETY: 仅单测内串行设置并由闭包结束后恢复 PICO_XRIZER_PATH。
    unsafe {
        std::env::set_var(ENV_XRIZER_PATH, &dyn_xrizer);
    }
    let dyn_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut switcher = OpenXrRuntimeSwitcher::new(
            active_rt.clone(),
            pico_manifest.clone(),
            fake_pico_so.clone(),
        )
        .with_steamvr_manifest(Some(steam_manifest.clone()))
        .with_openvr_paths_file(Some(openvr_paths.clone()))
        .with_dynamic_xrizer_detection();

        assert_eq!(
            switcher.activation_view(None, None).xrizer_detected_path,
            None
        );

        // 运行期新安装 xrizer
        fs::create_dir_all(dyn_xrizer.join("bin/linux64")).unwrap();
        fs::write(
            dyn_xrizer.join("bin/linux64/vrclient.so"),
            b"ELF-XRIZER-DYN",
        )
        .unwrap();
        let after_install = switcher.activation_view(None, None);
        assert_eq!(
            after_install.xrizer_detected_path.as_deref(),
            Some(dyn_xrizer.to_string_lossy().as_ref())
        );
        switcher.set_system_openxr_runtime(true).unwrap();
        assert!(switcher.is_xrizer_currently_active());
        assert!(takeover_state.is_file());
        assert!(
            !openvr_backup.exists(),
            "首次接管前原无 openvrpaths.vrpath，不应生成 .pico-rs-backup"
        );
    }));
    unsafe {
        match prev_env {
            Some(v) => std::env::set_var(ENV_XRIZER_PATH, v),
            None => std::env::remove_var(ENV_XRIZER_PATH),
        }
    }
    if let Err(p) = dyn_res {
        std::panic::resume_unwind(p);
    }

    // 2) 原本无 openvrpaths.vrpath，迁移 xrizer 到新目录后再次激活：绝不能把旧 xrizer 路径误存进 .pico-rs-backup；
    //    随后卸载新 xrizer 并模拟重启：has_pending_openvr_restore 仍为 true，切回 SteamXr 彻底清除死路径与元数据
    let migrated_xrizer = tmp.path().join("migrated-xrizer");
    fs::create_dir_all(migrated_xrizer.join("bin/linux64")).unwrap();
    fs::write(
        migrated_xrizer.join("bin/linux64/vrclient.so"),
        b"ELF-XRIZER-MIGRATED",
    )
    .unwrap();
    let mut migrated_switcher = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(migrated_xrizer.clone()));
    migrated_switcher.set_system_openxr_runtime(true).unwrap();
    assert!(
        !openvr_backup.exists(),
        "xrizer 路径迁移后重复激活绝不能将旧 xrizer 路径误备份进 .pico-rs-backup"
    );
    assert!(migrated_switcher.is_xrizer_currently_active());

    // 卸载新 xrizer 并重启（xrizer_dir = None）：仍能识别待还原残留并彻底删除死路径
    fs::remove_dir_all(&migrated_xrizer).unwrap();
    let mut restarted_after_uninstall = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(None);
    let view_uninstalled =
        restarted_after_uninstall.activation_view(None, Some(OpenXrRuntimeChoice::SteamXr));
    assert!(!view_uninstalled.is_xrizer_active);
    assert!(view_uninstalled.has_pending_openvr_restore);
    assert!(!view_uninstalled.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));

    restarted_after_uninstall
        .set_system_openxr_runtime(false)
        .unwrap();
    assert!(
        !openvr_paths.exists(),
        "原本无 openvrpaths.vrpath 且 xrizer 已卸载重启后，切回外部 SteamVR 必须移除残留死路径"
    );
    assert!(!takeover_state.exists());
    assert!(
        !restarted_after_uninstall
            .activation_view(None, Some(OpenXrRuntimeChoice::SteamXr))
            .has_pending_openvr_restore
    );

    // 3) 有原 SteamVR openvrpaths.vrpath 备份但后续卸载了 xrizer 且 active_runtime.json 已被外部改回 SteamVR：
    //    仍报告 has_pending_openvr_restore == true、不判 unchanged、暴露修复目标，且切回 SteamXr 原样还原
    let orig_vrpath_bytes = format!(
        "{{\"jsonid\":\"vrpathreg\",\"runtime\":[\"{}\"],\"version\":1}}\n",
        steamvr_dir.display()
    )
    .into_bytes();
    fs::write(&openvr_paths, &orig_vrpath_bytes).unwrap();
    fs::create_dir_all(migrated_xrizer.join("bin/linux64")).unwrap();
    fs::write(
        migrated_xrizer.join("bin/linux64/vrclient.so"),
        b"ELF-XRIZER-V3",
    )
    .unwrap();
    let mut with_backup = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(migrated_xrizer.clone()));
    with_backup.set_system_openxr_runtime(true).unwrap();
    assert!(openvr_backup.is_file());

    // 外部程序将 active_runtime.json 改回 SteamVR 并卸载 xrizer
    let _ = fs::remove_file(&active_rt);
    unix_fs::symlink(&steam_manifest, &active_rt).unwrap();
    fs::remove_dir_all(&migrated_xrizer).unwrap();
    let mut pending_restore_switcher = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest.clone()))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(None);
    let pending_view =
        pending_restore_switcher.activation_view(None, Some(OpenXrRuntimeChoice::SteamXr));
    assert!(pending_view.is_steamvr_active);
    assert!(!pending_view.is_xrizer_active);
    assert!(pending_view.has_pending_openvr_restore);
    assert!(!pending_view.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(
        pending_view.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    pending_restore_switcher
        .set_system_openxr_runtime(false)
        .unwrap();
    assert_eq!(fs::read(&openvr_paths).unwrap(), orig_vrpath_bytes);
    assert!(!openvr_backup.exists());
    assert!(!takeover_state.exists());

    // 4) 无线通道 Ch1 ChangeConfigEvent(GameRuntime) 在 active_runtime.json 已匹配但 openvrpaths.vrpath 失步时
    //    也必须同步修复或还原 openvrpaths.vrpath
    let xrizer_ch1 = tmp.path().join("ch1-xrizer");
    fs::create_dir_all(xrizer_ch1.join("bin/linux64")).unwrap();
    fs::write(
        xrizer_ch1.join("bin/linux64/vrclient.so"),
        b"ELF-XRIZER-CH1",
    )
    .unwrap();

    let shm = Arc::new(
        TrackingShmWriter::create(&format!("pico-ch1-xrizer-sync-{}", std::process::id())).unwrap(),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm));
    core.openxr_switcher = OpenXrRuntimeSwitcher::new(
        active_rt.clone(),
        pico_manifest.clone(),
        fake_pico_so.clone(),
    )
    .with_steamvr_manifest(Some(steam_manifest))
    .with_openvr_paths_file(Some(openvr_paths.clone()))
    .with_xrizer_dir(Some(xrizer_ch1.clone()));
    core.openxr_switcher
        .set_system_openxr_runtime(true)
        .unwrap();
    core.config_store
        .set_openxr_preferred_runtime(Some(OpenXrRuntimeChoice::OpenXr));
    // 模拟外部程序将 openvrpaths.vrpath 覆写回 SteamVR，但 active_runtime.json 仍指向 PICO XR 且 preferred == OpenXr
    fs::write(&openvr_paths, &orig_vrpath_bytes).unwrap();
    assert!(core.openxr_switcher.is_pico_currently_active());
    assert!(!core.openxr_switcher.is_xrizer_currently_active());

    let conn_id = core.allocate_conn_id();
    core.channel_table.register_switch_control(1, &[2]).unwrap();
    let grant = core.media_gate.grant();
    let session = AuthorizedSession::new("Test HMD".to_owned(), "127.0.0.1".to_owned(), grant, shm);
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    let ch1_openxr = encode_ch1_mux_frame(
        1,
        &Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ChangeConfigEvent {
            config_json_string: r#"{"game":{"runtime":"openxr"}}"#.to_owned(),
        })),
    )
    .unwrap();
    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id,
        frame: pico_protocol::frame::MuxFrame {
            channel: 1,
            payload: ch1_openxr.slice(5..),
        },
    });
    assert!(
        core.openxr_switcher.is_xrizer_currently_active(),
        "头显 Ch1 发来 GameRuntime=OpenXr 时，即使 active_runtime.json 已指向 PICO 也应同步修复失步的 openvrpaths.vrpath"
    );

    // 切到 SteamXr 时同样同步还原 openvrpaths.vrpath
    let ch1_steamxr = encode_ch1_mux_frame(
        1,
        &Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ChangeConfigEvent {
            config_json_string: r#"{"game":{"runtime":"steamxr"}}"#.to_owned(),
        })),
    )
    .unwrap();
    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id,
        frame: pico_protocol::frame::MuxFrame {
            channel: 1,
            payload: ch1_steamxr.slice(5..),
        },
    });
    assert!(!core.openxr_switcher.is_xrizer_currently_active());
    assert_eq!(fs::read(&openvr_paths).unwrap(), orig_vrpath_bytes);
    assert!(!openvr_backup.exists());
    assert!(!takeover_state.exists());
}
