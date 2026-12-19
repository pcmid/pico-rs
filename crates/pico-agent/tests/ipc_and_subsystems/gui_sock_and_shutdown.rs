use std::fs;
use std::os::unix::io::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::time::Duration;

use crate::harness::test_runtime_config;
use pico_agent::daemon_core::make_diag_log;
use pico_agent::gui_ipc::{
    DIAGNOSTIC_LOG_RING_CAPACITY, DiagnosticLogRing, read_control_frame, write_control_frame,
};
use pico_agent::openxr_runtime::OpenXrRuntimeSwitcher;
use pico_agent::runtime::{RuntimeControlCommand, start_agent_runtime};
use pico_ipc::control::{
    ControlClientMessage, ControlCommand, ControlHandshake, ControlServerMessage, DiagnosticFrame,
    DiagnosticLogLevel,
};
use pico_ipc::render::{
    CreateSessionRequest, RenderHandshakeRequest, RenderIpcClient, WaitFrameRequest,
};
use pico_ipc::scm_rights::{recv_json_with_fds, send_json_with_fds};
use pico_ipc::shm::{
    ControllerInputState, EyeGazeState, HandSkeletonState, MotionPoseState, PoseFrameData, Posef,
    Quatf, TrackingShmReader, Vec3f,
};
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;
use tokio::net::UnixStream;
use tokio::sync::oneshot;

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
