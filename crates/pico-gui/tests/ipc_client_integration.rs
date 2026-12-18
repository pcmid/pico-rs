use std::time::Duration;

use bytes::BytesMut;
use pico_gui::ipc_client::{
    ControlClientConfig, ControlClientError, ControlIpcClient, ControlLinkStatus,
    blocking_shutdown_agent_with_timeout,
};
use pico_gui::state::{LogSubscriptionController, NavPage, SystemDiagSubTab};
use pico_ipc::control::{
    AuthorizedSessionView, ConnectionStateView, ControlClientMessage, ControlCommand,
    ControlHandshakeAck, ControlServerMessage, DaemonStateView, DiagnosticFrame,
    DiagnosticLogEntry, DiagnosticLogLevel, OpenXrRuntimeActivationView, OpenXrRuntimeChoice,
    PendingConfirmView, StreamingSettings, TrackingTelemetryView, encode_control_frame,
    try_decode_control_frame,
};
use pico_ipc::time::WallUnixMs;
use pico_ipc::version::negotiate_version;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

async fn recv_client_msg(stream: &mut UnixStream, buf: &mut BytesMut) -> ControlClientMessage {
    loop {
        if let Some(msg) = try_decode_control_frame::<ControlClientMessage>(buf).unwrap() {
            return msg;
        }
        let n = stream.read_buf(buf).await.unwrap();
        assert!(n > 0, "模拟服务端读取客户端消息时意外遇到 EOF");
    }
}

async fn send_server_msg(stream: &mut UnixStream, msg: &ControlServerMessage) {
    let bytes = encode_control_frame(msg).unwrap();
    stream.write_all(&bytes).await.unwrap();
    stream.flush().await.unwrap();
}

async fn wait_until_connected(
    link_rx: &mut tokio::sync::watch::Receiver<ControlLinkStatus>,
) -> ControlLinkStatus {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let current = link_rx.borrow().clone();
            if current.is_connected() {
                return current;
            }
            link_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("等待连接建立超时")
}

async fn wait_until_offline(link_rx: &mut tokio::sync::watch::Receiver<ControlLinkStatus>) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let current = link_rx.borrow().clone();
            if matches!(current, ControlLinkStatus::OfflineReconnecting { .. }) {
                return;
            }
            link_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("等待断线进入重连状态超时")
}

#[tokio::test]
async fn handshake_countdown_out_of_order_oneshot_watch_snapshot_and_tracking_telemetry() {
    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("gui.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = BytesMut::new();

        // 1) 校验握手默认订阅级别为 Warn，并携带 30 秒倒计时剩余值返回 HandshakeAck
        let hs = recv_client_msg(&mut stream, &mut buf).await;
        let negotiated = match hs {
            ControlClientMessage::Handshake(hs) => {
                assert_eq!(hs.initial_log_level, DiagnosticLogLevel::Warn);
                negotiate_version(hs.client_version).unwrap()
            }
            other => panic!("期望 Handshake，收到 {other:?}"),
        };

        let initial_state = DaemonStateView {
            revision: 1,
            manual_detect_endpoint: Some("192.168.50.16:52766".to_owned()),
            connection_state: ConnectionStateView::AwaitingWirelessConfirm(PendingConfirmView {
                request_token: 88,
                hmd_name: "PICO Space Pro".to_owned(),
                peer_ip: "192.168.51.16".to_owned(),
                remaining_ms: 23_500,
            }),
            disconnect_enabled: true,
            ..DaemonStateView::default()
        };
        send_server_msg(
            &mut stream,
            &ControlServerMessage::HandshakeAck(Box::new(ControlHandshakeAck {
                negotiated_version: negotiated,
                initial_state,
            })),
        )
        .await;

        // 2) 接收 3 条并发控制命令，并故意乱序返回响应（req3 -> req1(Err) -> req2(Ok)）
        let mut req_ids = Vec::new();
        for _ in 0..3 {
            match recv_client_msg(&mut stream, &mut buf).await {
                ControlClientMessage::Request { request_id, .. } => req_ids.push(request_id),
                other => panic!("期望标准控制请求，收到 {other:?}"),
            }
        }
        for (request_id, result) in [
            (req_ids[2], Ok(())),
            (req_ids[0], Err("参数冲突：请求 1 拒绝".to_owned())),
            (req_ids[1], Ok(())),
        ] {
            send_server_msg(
                &mut stream,
                &ControlServerMessage::Response { request_id, result },
            )
            .await;
        }

        // 3) 推送最新状态快照与 DiagnosticFrame::TrackingTelemetry 实时遥测
        let next_snapshot = DaemonStateView {
            revision: 2,
            connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
                hmd_name: "PICO Space Pro".to_owned(),
                peer_ip: "192.168.51.16".to_owned(),
                hmd_battery_percent: Some(91),
                left_controller_battery_percent: Some(77),
                right_controller_battery_percent: Some(83),
                is_dp_vr: false,
            }),
            disconnect_enabled: true,
            openxr_active_sessions: 1,
            openxr_runtime: OpenXrRuntimeActivationView {
                is_pico_active: true,
                is_steamvr_active: false,
                preferred_runtime: Some(OpenXrRuntimeChoice::OpenXr),
                active_manifest_path: Some("/tmp/active_runtime.json".to_owned()),
                can_rollback: true,
                last_error: None,
                ..OpenXrRuntimeActivationView::default()
            },
            ..DaemonStateView::default()
        };
        send_server_msg(
            &mut stream,
            &ControlServerMessage::StateSnapshot(Box::new(next_snapshot)),
        )
        .await;

        send_server_msg(
            &mut stream,
            &ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
                timestamp: WallUnixMs::now(),
                telemetry: TrackingTelemetryView {
                    session_generation: 3,
                    hmd_online: true,
                    hmd_position: [0.1, 1.72, -0.2],
                    hmd_orientation: [0.0, 0.0, 0.0, 1.0],
                    left_controller_online: true,
                    right_controller_online: true,
                    tracking_hz: 90.0,
                    published_pose_count: 450,
                    rtt_us: 2_800,
                    ntp_offset_ns: -500_000,
                    aligned_offset_ns: -490_000,
                    residual_offset_ns: -10_000,
                    clock_synced: true,
                    clock_drift_ns: -500_000,
                    hand_tracking_active: true,
                    eye_tracking_active: true,
                    face_tracking_active: true,
                },
            }),
        )
        .await;

        send_server_msg(
            &mut stream,
            &ControlServerMessage::Diagnostic(DiagnosticFrame::StreamingTelemetry {
                timestamp: WallUnixMs::now(),
                telemetry: Box::new(pico_ipc::control::StreamingTelemetryView {
                    mode: pico_ipc::control::ActiveStreamingMode::Desktop,
                    encoder_backend: "Vulkan Video".to_owned(),
                    codec_name: "HEVC".to_owned(),
                    visible_width: 1920,
                    visible_height: 1080,
                    coded_width: 1920,
                    coded_height: 1088,
                    active_video_tracks: 1,
                    push_fps: 60.0,
                    push_bitrate_kbps: 24_500,
                    target_bitrate_kbps: 25_000,
                    pushed_frame_count: 120,
                    udp_probe_rtt_us: 3_400,
                    udp_probe_loss_ratio: 0.0,
                    udp_probe_active: true,
                    desktop_displays: vec![pico_ipc::control::DesktopDisplayStreamStatView {
                        display_name: "主显示器 1".to_owned(),
                        width: 1920,
                        height: 1080,
                        fps: 60,
                        target_fps: 60,
                    }],
                    abr_active: false,
                    abr_ceiling_bitrate_kbps: 25_000,
                    abr_qos_ratio: 0.98,
                    ..pico_ipc::control::StreamingTelemetryView::default()
                }),
            }),
        )
        .await;

        // 4) 验证 ConnectManualPeer 与 SetSystemOpenXrRuntime 命令准确到达
        for _ in 0..2 {
            match recv_client_msg(&mut stream, &mut buf).await {
                ControlClientMessage::Request {
                    request_id,
                    command: ControlCommand::ConnectManualPeer { peer_ip, peer_port },
                } => {
                    assert_eq!(peer_ip, "192.168.51.16");
                    assert_eq!(peer_port, Some(33263));
                    send_server_msg(
                        &mut stream,
                        &ControlServerMessage::Response {
                            request_id,
                            result: Ok(()),
                        },
                    )
                    .await;
                }
                ControlClientMessage::Request {
                    request_id,
                    command: ControlCommand::SetSystemOpenXrRuntime { activate_pico },
                } => {
                    assert!(activate_pico);
                    send_server_msg(
                        &mut stream,
                        &ControlServerMessage::Response {
                            request_id,
                            result: Ok(()),
                        },
                    )
                    .await;
                }
                other => panic!("收到非预期控制消息 {other:?}"),
            }
        }

        // 5) 等待关窗发送 Detach
        let detach = recv_client_msg(&mut stream, &mut buf).await;
        assert_eq!(detach, ControlClientMessage::Detach);
    });

    let mut cfg = ControlClientConfig::new(sock_path);
    cfg.initial_backoff = Duration::from_millis(20);
    let (handle, _log_rx) = ControlIpcClient::spawn(cfg);

    let mut link_rx = handle.link_receiver();
    wait_until_connected(&mut link_rx).await;

    // 校验首包 HandshakeAck 倒计时剩余值
    let initial = handle.latest_state();
    assert_eq!(initial.state.revision, 1);
    match &initial.state.connection_state {
        ConnectionStateView::AwaitingWirelessConfirm(p) => {
            assert_eq!(p.request_token, 88);
            assert_eq!(p.remaining_ms, 23_500);
        }
        other => panic!("期望首包为 AwaitingWirelessConfirm，实际为 {other:?}"),
    }

    // 并发发出 3 条命令并校验乱序响应的精确 oneshot 匹配
    let f1 = handle.send_command(ControlCommand::UpdateStreamingSettings(
        StreamingSettings::default(),
    ));
    let f2 = handle.send_command(ControlCommand::UpdateConnectPolicy {
        confirm_wireless_connect: true,
        auto_connect: true,
        auto_km_reverse_control: false,
    });
    let f3 = handle.send_command(ControlCommand::RespondWirelessConfirm {
        request_token: 88,
        accept: true,
    });
    let (r1, r2, r3) = tokio::join!(f1, f2, f3);
    assert!(matches!(
        r1,
        Err(ControlClientError::ServerRejected(ref msg)) if msg.contains("请求 1 拒绝")
    ));
    assert!(r2.is_ok());
    assert!(r3.is_ok());

    // 校验 watch 消费到最新快照与 TrackingTelemetry
    let mut state_rx = handle.state_receiver();
    tokio::time::timeout(Duration::from_secs(2), async {
        while state_rx.borrow().state.revision < 2 {
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(state_rx.borrow().state.openxr_runtime.is_pico_active);

    let mut track_rx = handle.tracking_telemetry_receiver();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if track_rx
                .borrow()
                .as_ref()
                .is_some_and(|s| s.telemetry.published_pose_count == 450)
            {
                break;
            }
            track_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    // 校验手动 IP 连接与 OpenXR 激活命令
    handle
        .connect_manual_peer("192.168.51.16".to_owned(), Some(33263))
        .await
        .unwrap();
    handle.set_system_openxr_runtime(true).await.unwrap();

    // 关窗发送 Detach
    handle.detach(Some(Duration::from_millis(250))).await;
    server_task.await.unwrap();
}

#[tokio::test]
async fn log_flood_5000_entries_never_stalls_watch_state_or_oneshot_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("gui.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = BytesMut::new();

        let hs = recv_client_msg(&mut stream, &mut buf).await;
        let negotiated = match hs {
            ControlClientMessage::Handshake(hs) => negotiate_version(hs.client_version).unwrap(),
            other => panic!("期望 Handshake，收到 {other:?}"),
        };
        send_server_msg(
            &mut stream,
            &ControlServerMessage::HandshakeAck(Box::new(ControlHandshakeAck {
                negotiated_version: negotiated,
                initial_state: DaemonStateView {
                    revision: 1,
                    ..DaemonStateView::default()
                },
            })),
        )
        .await;

        // 连续灌入 5,000 条日志（100 批 × 50 条）远超客户端小容量日志通道（容量 4）
        for batch_idx in 0..100u64 {
            let entries: Vec<DiagnosticLogEntry> = (0..50u64)
                .map(|i| DiagnosticLogEntry {
                    timestamp: WallUnixMs::from_raw_ms(10_000 + batch_idx * 50 + i),
                    level: DiagnosticLogLevel::Warn,
                    target: "pico_agent::flood".to_owned(),
                    message: format!("burst log #{batch_idx}-{i}"),
                })
                .collect();
            send_server_msg(
                &mut stream,
                &ControlServerMessage::Diagnostic(DiagnosticFrame::LogBatch {
                    dropped_logs: if batch_idx == 0 { 123 } else { 0 },
                    entries,
                }),
            )
            .await;
        }

        // 紧接着在 5,000 条日志洪峰之后发送最新状态快照
        send_server_msg(
            &mut stream,
            &ControlServerMessage::StateSnapshot(Box::new(DaemonStateView {
                revision: 99,
                manual_detect_endpoint: Some("192.168.50.99:52766".to_owned()),
                ..DaemonStateView::default()
            })),
        )
        .await;

        // 应答客户端发来的控制命令并等待 Detach
        match recv_client_msg(&mut stream, &mut buf).await {
            ControlClientMessage::Request { request_id, .. } => {
                send_server_msg(
                    &mut stream,
                    &ControlServerMessage::Response {
                        request_id,
                        result: Ok(()),
                    },
                )
                .await;
            }
            other => panic!("期望标准控制命令，收到 {other:?}"),
        }

        let detach = recv_client_msg(&mut stream, &mut buf).await;
        assert_eq!(detach, ControlClientMessage::Detach);
    });

    let mut cfg = ControlClientConfig::new(sock_path);
    cfg.log_channel_capacity = 4; // 故意缩小日志队列，验证背压本地丢弃而不卡死主读循环
    let (handle, mut log_rx) = ControlIpcClient::spawn(cfg);

    let mut link_rx = handle.link_receiver();
    wait_until_connected(&mut link_rx).await;

    // 不消费 log_rx 的前提下，验证 5,000 条日志洪峰后 watch 快照与 oneshot 命令均立即畅通
    let mut state_rx = handle.state_receiver();
    tokio::time::timeout(Duration::from_secs(3), async {
        while state_rx.borrow().state.revision < 99 {
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("5,000 条日志压力下 watch 状态更新绝不能卡死");

    tokio::time::timeout(
        Duration::from_secs(2),
        handle.send_command(ControlCommand::DisconnectActiveSession),
    )
    .await
    .expect("5,000 条日志压力下控制命令绝不能卡死")
    .unwrap();

    // 验证保留与丢弃日志计数守恒（5000 条 + 服务端上报 123 条）
    let mut received_entries = 0u64;
    let mut server_dropped = 0u64;
    while let Ok(batch) = log_rx.try_recv() {
        server_dropped += batch.dropped_logs;
        received_entries += batch.entries.len() as u64;
    }
    let client_dropped = handle.take_client_dropped_logs();
    assert!(
        client_dropped > 0,
        "小容量诊断队列在 5,000 条日志洪峰下应触发背压本地丢弃"
    );
    assert_eq!(received_entries + server_dropped + client_dropped, 5_123);

    handle.detach(Some(Duration::from_millis(250))).await;
    server_task.await.unwrap();
}

#[tokio::test]
async fn dynamic_log_level_upgrade_restore_disconnect_oneshot_fail_and_reconnect_resync() {
    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("gui.sock");
    let (observed_levels_tx, mut observed_levels_rx) = mpsc::unbounded_channel();
    let (allow_second_bind_tx, allow_second_bind_rx) = tokio::sync::oneshot::channel();

    let sock_for_server = sock_path.clone();
    let server_task = tokio::spawn(async move {
        // === 第 1 轮连接：握手 Warn -> 切 Debug -> 切 Trace -> 收挂起命令后突然断线 ===
        let listener1 = UnixListener::bind(&sock_for_server).unwrap();
        let (mut stream1, _) = listener1.accept().await.unwrap();
        let mut buf1 = BytesMut::new();

        let hs1 = recv_client_msg(&mut stream1, &mut buf1).await;
        let negotiated1 = match hs1 {
            ControlClientMessage::Handshake(hs) => {
                observed_levels_tx.send(hs.initial_log_level).unwrap();
                negotiate_version(hs.client_version).unwrap()
            }
            other => panic!("期望首轮 Handshake，收到 {other:?}"),
        };
        send_server_msg(
            &mut stream1,
            &ControlServerMessage::HandshakeAck(Box::new(ControlHandshakeAck {
                negotiated_version: negotiated1,
                initial_state: DaemonStateView {
                    revision: 10,
                    ..DaemonStateView::default()
                },
            })),
        )
        .await;

        for expected in [DiagnosticLogLevel::Debug, DiagnosticLogLevel::Trace] {
            match recv_client_msg(&mut stream1, &mut buf1).await {
                ControlClientMessage::Request {
                    request_id,
                    command: ControlCommand::SetLogLevel { min_level },
                } => {
                    assert_eq!(min_level, expected);
                    observed_levels_tx.send(min_level).unwrap();
                    send_server_msg(
                        &mut stream1,
                        &ControlServerMessage::Response {
                            request_id,
                            result: Ok(()),
                        },
                    )
                    .await;
                }
                other => panic!("期望 SetLogLevel({expected:?})，收到 {other:?}"),
            }
        }

        // 读到一条挂起命令但不应答，直接断开连接模拟后台重启
        let _in_flight = recv_client_msg(&mut stream1, &mut buf1).await;
        drop(stream1);
        drop(listener1);
        let _ = std::fs::remove_file(&sock_for_server);

        // 等待客户端感知离线进入重连，随后重新监听 gui.sock
        allow_second_bind_rx.await.unwrap();
        let listener2 = UnixListener::bind(&sock_for_server).unwrap();
        let (mut stream2, _) = listener2.accept().await.unwrap();
        let mut buf2 = BytesMut::new();

        // === 第 2 轮重连：握手自动携带当前日志订阅级别 Trace，随后离开日志页收到 SetLogLevel(Warn) ===
        let hs2 = recv_client_msg(&mut stream2, &mut buf2).await;
        let negotiated2 = match hs2 {
            ControlClientMessage::Handshake(hs) => {
                observed_levels_tx.send(hs.initial_log_level).unwrap();
                negotiate_version(hs.client_version).unwrap()
            }
            other => panic!("期望重连 Handshake，收到 {other:?}"),
        };
        send_server_msg(
            &mut stream2,
            &ControlServerMessage::HandshakeAck(Box::new(ControlHandshakeAck {
                negotiated_version: negotiated2,
                initial_state: DaemonStateView {
                    revision: 20,
                    ..DaemonStateView::default()
                },
            })),
        )
        .await;

        match recv_client_msg(&mut stream2, &mut buf2).await {
            ControlClientMessage::Request {
                request_id,
                command: ControlCommand::SetLogLevel { min_level },
            } => {
                assert_eq!(min_level, DiagnosticLogLevel::Warn);
                observed_levels_tx.send(min_level).unwrap();
                send_server_msg(
                    &mut stream2,
                    &ControlServerMessage::Response {
                        request_id,
                        result: Ok(()),
                    },
                )
                .await;
            }
            other => panic!("离开日志页后期望 SetLogLevel(Warn)，收到 {other:?}"),
        }

        let detach = recv_client_msg(&mut stream2, &mut buf2).await;
        assert_eq!(detach, ControlClientMessage::Detach);
    });

    let mut cfg = ControlClientConfig::new(sock_path);
    cfg.initial_backoff = Duration::from_millis(30);
    cfg.max_backoff = Duration::from_millis(80);
    let (handle, _log_rx) = ControlIpcClient::spawn(cfg);

    let mut link_rx = handle.link_receiver();
    wait_until_connected(&mut link_rx).await;

    // 1) 连接建立默认订阅 Warn
    assert_eq!(
        observed_levels_rx.recv().await,
        Some(DiagnosticLogLevel::Warn)
    );

    // 2) 切到系统与诊断 -> 诊断日志子视图，再选 Debug / Trace 动态提级
    let mut sub = LogSubscriptionController::default();
    assert_eq!(sub.switch_page(NavPage::SystemDiag), None);
    assert_eq!(
        sub.switch_diag_sub_tab(SystemDiagSubTab::DiagnosticLogs),
        None
    );

    let lvl_debug = sub.select_log_level(DiagnosticLogLevel::Debug).unwrap();
    handle.set_log_level(lvl_debug).await.unwrap();
    assert_eq!(
        observed_levels_rx.recv().await,
        Some(DiagnosticLogLevel::Debug)
    );

    let lvl_trace = sub.select_log_level(DiagnosticLogLevel::Trace).unwrap();
    handle.set_log_level(lvl_trace).await.unwrap();
    assert_eq!(
        observed_levels_rx.recv().await,
        Some(DiagnosticLogLevel::Trace)
    );

    // 3) 断线时挂起的 oneshot 立即返回 Disconnected 错误，绝不挂死
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        handle.send_command(ControlCommand::DisconnectActiveSession),
    )
    .await
    .expect("断线时挂起的 oneshot 绝不能永久挂死")
    .unwrap_err();
    assert!(matches!(err, ControlClientError::Disconnected));

    // 4) 进入离线重连态后重启模拟服务端，验证自动重连并同步当前订阅级别 Trace
    wait_until_offline(&mut link_rx).await;
    allow_second_bind_tx.send(()).unwrap();

    wait_until_connected(&mut link_rx).await;
    assert_eq!(handle.latest_state().state.revision, 20);
    assert_eq!(
        observed_levels_rx.recv().await,
        Some(DiagnosticLogLevel::Trace)
    );

    // 5) 离开系统与诊断页立即自动发回 SetLogLevel(Warn)
    let lvl_warn = sub.switch_page(NavPage::Device).unwrap();
    handle.set_log_level(lvl_warn).await.unwrap();
    assert_eq!(
        observed_levels_rx.recv().await,
        Some(DiagnosticLogLevel::Warn)
    );

    handle.detach(Some(Duration::from_millis(250))).await;
    server_task.await.unwrap();
}

#[tokio::test]
async fn starts_offline_backoff_reconnects_receives_link_telemetry_and_detaches_without_hanging() {
    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("gui.sock");

    // 1) 在 gui.sock 尚不存在时启动客户端：必须切入离线重连态且命令立即返回 Offline（不挂死）
    let mut cfg = ControlClientConfig::new(sock_path.clone());
    cfg.initial_backoff = Duration::from_millis(25);
    cfg.max_backoff = Duration::from_millis(60);
    let (handle, _log_rx) = ControlIpcClient::spawn(cfg);

    let mut link_rx = handle.link_receiver();
    wait_until_offline(&mut link_rx).await;

    let offline_err = handle
        .send_command(ControlCommand::DisconnectActiveSession)
        .await
        .unwrap_err();
    assert!(matches!(offline_err, ControlClientError::Offline));

    // 2) 启动模拟服务端，验证自动退避重连成功并收到 LinkTelemetry
    let listener = UnixListener::bind(&sock_path).unwrap();
    let server_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = BytesMut::new();
        let hs = recv_client_msg(&mut stream, &mut buf).await;
        let negotiated = match hs {
            ControlClientMessage::Handshake(h) => negotiate_version(h.client_version).unwrap(),
            other => panic!("期望 Handshake，收到 {other:?}"),
        };
        send_server_msg(
            &mut stream,
            &ControlServerMessage::HandshakeAck(Box::new(ControlHandshakeAck {
                negotiated_version: negotiated,
                initial_state: DaemonStateView {
                    revision: 7,
                    manual_detect_endpoint: Some("192.168.50.16:52766".to_owned()),
                    ..DaemonStateView::default()
                },
            })),
        )
        .await;
        send_server_msg(
            &mut stream,
            &ControlServerMessage::Diagnostic(DiagnosticFrame::LinkTelemetry {
                timestamp: WallUnixMs::now(),
                rtt_us: 4_321,
                rx_kbps: 120_000,
            }),
        )
        .await;

        let detach = recv_client_msg(&mut stream, &mut buf).await;
        assert_eq!(detach, ControlClientMessage::Detach);
    });

    wait_until_connected(&mut link_rx).await;
    assert_eq!(handle.latest_state().state.revision, 7);

    let mut link_tele_rx = handle.link_telemetry_receiver();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if link_tele_rx
                .borrow()
                .is_some_and(|s| s.rtt_us == 4_321 && s.rx_kbps == 120_000)
            {
                break;
            }
            link_tele_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    // 3) 正常 Detach 与离线状态下的 Detach 均能在短超时内迅速返回
    tokio::time::timeout(
        Duration::from_secs(1),
        handle.detach(Some(Duration::from_millis(150))),
    )
    .await
    .expect("Detach 不应阻塞关窗");
    server_task.await.unwrap();

    // 重复调用 Detach 幂等且不阻塞
    tokio::time::timeout(
        Duration::from_millis(300),
        handle.detach(Some(Duration::from_millis(100))),
    )
    .await
    .expect("重复 Detach 应立即返回");
}

#[tokio::test]
async fn ipc_client_clears_tracking_and_link_telemetry_after_agent_shutdown_or_disconnect() {
    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("gui.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = BytesMut::new();

        let hs = recv_client_msg(&mut stream, &mut buf).await;
        let negotiated = match hs {
            ControlClientMessage::Handshake(h) => negotiate_version(h.client_version).unwrap(),
            other => panic!("期望 Handshake，收到 {other:?}"),
        };
        let active_tracking = TrackingTelemetryView {
            session_generation: 3,
            hmd_online: true,
            tracking_hz: 90.0,
            published_pose_count: 500,
            rtt_us: 3_100,
            clock_synced: true,
            clock_drift_ns: 200_000,
            ..TrackingTelemetryView::default()
        };
        send_server_msg(
            &mut stream,
            &ControlServerMessage::HandshakeAck(Box::new(ControlHandshakeAck {
                negotiated_version: negotiated,
                initial_state: DaemonStateView {
                    revision: 5,
                    tracking_telemetry: active_tracking.clone(),
                    ..DaemonStateView::default()
                },
            })),
        )
        .await;
        send_server_msg(
            &mut stream,
            &ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
                timestamp: WallUnixMs::now(),
                telemetry: active_tracking,
            }),
        )
        .await;
        send_server_msg(
            &mut stream,
            &ControlServerMessage::Diagnostic(DiagnosticFrame::LinkTelemetry {
                timestamp: WallUnixMs::now(),
                rtt_us: 3_100,
                rx_kbps: 180_000,
            }),
        )
        .await;

        // 收到 ShutdownAgent 后仅回包 Ok 并直接断开（模拟后台立即退出、未额外推送归零帧）
        match recv_client_msg(&mut stream, &mut buf).await {
            ControlClientMessage::Request {
                request_id,
                command: ControlCommand::ShutdownAgent,
            } => {
                send_server_msg(
                    &mut stream,
                    &ControlServerMessage::Response {
                        request_id,
                        result: Ok(()),
                    },
                )
                .await;
            }
            other => panic!("期望 ShutdownAgent，收到 {other:?}"),
        }
        drop(stream);
        drop(listener);
    });

    let mut cfg = ControlClientConfig::new(sock_path);
    cfg.initial_backoff = Duration::from_millis(30);
    cfg.max_backoff = Duration::from_millis(80);
    let (handle, _log_rx) = ControlIpcClient::spawn(cfg);

    let mut link_rx = handle.link_receiver();
    wait_until_connected(&mut link_rx).await;

    let mut track_rx = handle.tracking_telemetry_receiver();
    let mut link_tele_rx = handle.link_telemetry_receiver();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if track_rx
                .borrow()
                .as_ref()
                .is_some_and(|s| s.telemetry.published_pose_count == 500)
                && link_tele_rx.borrow().is_some_and(|s| s.rx_kbps == 180_000)
            {
                break;
            }
            tokio::select! {
                _ = track_rx.changed() => {}
                _ = link_tele_rx.changed() => {}
            }
        }
    })
    .await
    .unwrap();

    // 触发后台停止并等待链路转为离线
    handle.shutdown_agent().await.unwrap();
    wait_until_offline(&mut link_rx).await;

    assert!(
        handle.latest_link_telemetry().is_none(),
        "后台停止/断连后必须同步清空 link_telemetry_tx"
    );
    assert!(
        handle.latest_tracking_telemetry().is_none(),
        "后台停止/断连后必须同步清空 tracking_telemetry_tx"
    );

    handle.detach(Some(Duration::from_millis(150))).await;
    server_task.await.unwrap();
}

#[test]
fn blocking_shutdown_agent_on_non_tokio_os_thread_sends_shutdown_without_panic() {
    let rt = std::sync::Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap(),
    );

    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("gui.sock");
    let listener = rt.block_on(async { UnixListener::bind(&sock_path).unwrap() });

    let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel::<bool>();
    let server_task = rt.spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = BytesMut::new();

        let negotiated = match recv_client_msg(&mut stream, &mut buf).await {
            ControlClientMessage::Handshake(hs) => negotiate_version(hs.client_version).unwrap(),
            other => panic!("expected Handshake, got {other:?}"),
        };
        send_server_msg(
            &mut stream,
            &ControlServerMessage::HandshakeAck(Box::new(ControlHandshakeAck {
                negotiated_version: negotiated,
                initial_state: DaemonStateView::default(),
            })),
        )
        .await;

        match recv_client_msg(&mut stream, &mut buf).await {
            ControlClientMessage::Request {
                request_id,
                command: ControlCommand::ShutdownAgent,
            } => {
                let _ = shutdown_tx.send(true);
                send_server_msg(
                    &mut stream,
                    &ControlServerMessage::Response {
                        request_id,
                        result: Ok(()),
                    },
                )
                .await;
            }
            other => panic!("expected ShutdownAgent, got {other:?}"),
        }
    });

    let (handle, _log_rx) = rt.block_on(async {
        let mut cfg = ControlClientConfig::new(sock_path);
        cfg.initial_backoff = Duration::from_millis(25);
        cfg.max_backoff = Duration::from_millis(80);
        let (handle, log_rx) = ControlIpcClient::spawn(cfg);
        let mut link_rx = handle.link_receiver();
        wait_until_connected(&mut link_rx).await;
        (handle, log_rx)
    });

    // 模拟 GPUI 主线程：在完全脱离 Tokio runtime 上下文的普通操作系统线程中调用停服关闭逻辑
    let rt_for_thread = std::sync::Arc::clone(&rt);
    let handle_for_thread = handle.clone();
    let shutdown_res = std::thread::spawn(move || {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "test thread must not be inside a Tokio runtime context"
        );
        blocking_shutdown_agent_with_timeout(
            &rt_for_thread,
            &handle_for_thread,
            Duration::from_millis(600),
        )
    })
    .join()
    .expect("blocking_shutdown_agent_with_timeout must not panic on non-Tokio thread");

    assert!(
        shutdown_res.is_ok(),
        "expected ShutdownAgent to succeed, got {shutdown_res:?}"
    );
    assert!(
        shutdown_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false),
        "mock IPC server must receive ControlCommand::ShutdownAgent"
    );

    rt.block_on(async {
        handle.detach(Some(Duration::from_millis(100))).await;
        server_task.await.unwrap();
    });
}

#[test]
fn enqueue_command_preserves_strict_fifo_order_from_non_tokio_ui_thread_under_multi_worker_runtime()
{
    let rt = std::sync::Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap(),
    );

    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("gui-fifo.sock");
    let listener = {
        let _guard = rt.enter();
        UnixListener::bind(&sock_path).unwrap()
    };

    const COUNT: u8 = 32;
    let server_task = rt.spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = BytesMut::new();

        let negotiated = match recv_client_msg(&mut stream, &mut buf).await {
            ControlClientMessage::Handshake(hs) => negotiate_version(hs.client_version).unwrap(),
            other => panic!("expected Handshake, got {other:?}"),
        };
        send_server_msg(
            &mut stream,
            &ControlServerMessage::HandshakeAck(Box::new(ControlHandshakeAck {
                negotiated_version: negotiated,
                initial_state: DaemonStateView::default(),
            })),
        )
        .await;

        let mut seen = Vec::with_capacity(COUNT as usize);
        for _ in 0..COUNT {
            match recv_client_msg(&mut stream, &mut buf).await {
                ControlClientMessage::Request {
                    request_id,
                    command: ControlCommand::UpdateStreamingSettings(s),
                } => {
                    seen.push(s.desktop_sharpen_pct);
                    send_server_msg(
                        &mut stream,
                        &ControlServerMessage::Response {
                            request_id,
                            result: Ok(()),
                        },
                    )
                    .await;
                }
                other => panic!("expected UpdateStreamingSettings, got {other:?}"),
            }
        }
        seen
    });

    let (handle, _log_rx) = rt.block_on(async {
        let cfg = ControlClientConfig::new(sock_path);
        let (handle, log_rx) = ControlIpcClient::spawn(cfg);
        let mut link_rx = handle.link_receiver();
        wait_until_connected(&mut link_rx).await;
        (handle, log_rx)
    });

    // 模拟单线程 GPUI UI 主线程连续快速调用 enqueue_command
    let handle_ui = handle.clone();
    let receivers = std::thread::spawn(move || {
        let mut rxs = Vec::with_capacity(COUNT as usize);
        for i in 1..=COUNT {
            let s = StreamingSettings {
                desktop_sharpen_pct: i,
                ..StreamingSettings::default()
            };
            rxs.push(handle_ui.enqueue_command(ControlCommand::UpdateStreamingSettings(s)));
        }
        rxs
    })
    .join()
    .unwrap();

    let seen_order = rt.block_on(async {
        for rx in receivers {
            rx.await.unwrap().unwrap();
        }
        let seen = server_task.await.unwrap();
        handle.detach(Some(Duration::from_millis(100))).await;
        seen
    });

    let expected: Vec<u8> = (1..=COUNT).collect();
    assert_eq!(seen_order, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn latest_state_pre_submit_reconcile_merges_mid_debounce_and_immediate_snapshots_without_poll_tick()
 {
    use pico_gui::state::SettingsFormState;
    use pico_ipc::control::AudioOutputMode;

    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("gui-debounce-reconcile.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let (push1_tx, push1_rx) = tokio::sync::oneshot::channel::<()>();
    let (pushed1_tx, pushed1_rx) = tokio::sync::oneshot::channel::<()>();
    let (push2_tx, push2_rx) = tokio::sync::oneshot::channel::<()>();
    let (pushed2_tx, pushed2_rx) = tokio::sync::oneshot::channel::<()>();

    let server_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = BytesMut::new();

        let negotiated = match recv_client_msg(&mut stream, &mut buf).await {
            ControlClientMessage::Handshake(hs) => negotiate_version(hs.client_version).unwrap(),
            other => panic!("expected Handshake, got {other:?}"),
        };
        send_server_msg(
            &mut stream,
            &ControlServerMessage::HandshakeAck(Box::new(ControlHandshakeAck {
                negotiated_version: negotiated,
                initial_state: DaemonStateView::default(),
            })),
        )
        .await;

        // 200ms 防抖窗口内（模拟 160ms 时刻、早于 poll_task 100ms tick）后台推送 audio_output = Hmd
        push1_rx.await.unwrap();
        let mut snap1 = DaemonStateView {
            revision: 1,
            ..DaemonStateView::default()
        };
        snap1.streaming_settings.audio_output = AudioOutputMode::Hmd;
        send_server_msg(
            &mut stream,
            &ControlServerMessage::StateSnapshot(Box::new(snap1)),
        )
        .await;
        let _ = pushed1_tx.send(());

        let received_streaming = match recv_client_msg(&mut stream, &mut buf).await {
            ControlClientMessage::Request {
                request_id,
                command: ControlCommand::UpdateStreamingSettings(s),
            } => {
                send_server_msg(
                    &mut stream,
                    &ControlServerMessage::Response {
                        request_id,
                        result: Ok(()),
                    },
                )
                .await;
                s
            }
            other => panic!("expected UpdateStreamingSettings, got {other:?}"),
        };

        // 再推送一帧未经过 poll_task 消费的连接策略变更（confirm_wireless_connect = false）
        push2_rx.await.unwrap();
        let mut snap2 = DaemonStateView {
            revision: 2,
            streaming_settings: received_streaming.clone(),
            ..DaemonStateView::default()
        };
        snap2.connect_policy.confirm_wireless_connect = false;
        send_server_msg(
            &mut stream,
            &ControlServerMessage::StateSnapshot(Box::new(snap2)),
        )
        .await;
        let _ = pushed2_tx.send(());

        let received_policy = match recv_client_msg(&mut stream, &mut buf).await {
            ControlClientMessage::Request {
                request_id,
                command:
                    ControlCommand::UpdateConnectPolicy {
                        confirm_wireless_connect,
                        auto_connect,
                        auto_km_reverse_control,
                    },
            } => {
                send_server_msg(
                    &mut stream,
                    &ControlServerMessage::Response {
                        request_id,
                        result: Ok(()),
                    },
                )
                .await;
                (
                    confirm_wireless_connect,
                    auto_connect,
                    auto_km_reverse_control,
                )
            }
            other => panic!("expected UpdateConnectPolicy, got {other:?}"),
        };

        (received_streaming, received_policy)
    });

    let cfg = ControlClientConfig::new(sock_path);
    let (handle, _log_rx) = ControlIpcClient::spawn(cfg);
    let mut link_rx = handle.link_receiver();
    wait_until_connected(&mut link_rx).await;

    // 1) 用户编辑 desktop_sharpen_pct = 54 进入防抖，不启动任何 100ms poll_task
    let mut form = SettingsFormState::from_daemon_state(&handle.latest_state().state);
    form.set_desktop_sharpen_pct(54).unwrap();
    let seq = form.schedule_debounced_streaming();

    push1_tx.send(()).unwrap();
    pushed1_rx.await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while handle.latest_state().state.revision < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // 防抖到期前先用 handle.latest_state() 预合并，再调用 consume_debounced_streaming
    form.sync_from_daemon(&handle.latest_state().state);
    let cmd = form
        .consume_debounced_streaming(seq)
        .unwrap()
        .expect("debounced command");
    let applied = form.draft_streaming.clone();
    let wid1 = form.begin_tracked_write();
    handle.enqueue_command(cmd).await.unwrap().unwrap();
    form.finish_tracked_streaming_write_ok(wid1, applied);

    // 2) 立即修改连接策略 auto_connect = true 前，先用 handle.latest_state() 预合并未轮询的 revision = 2
    push2_tx.send(()).unwrap();
    pushed2_rx.await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while handle.latest_state().state.revision < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    form.sync_from_daemon(&handle.latest_state().state);
    let pol_cmd = form
        .apply_policy_immediate(|p| p.auto_connect = true)
        .expect("policy command");
    let pol_applied = form.draft_policy.clone();
    let wid2 = form.begin_tracked_write();
    handle.enqueue_command(pol_cmd).await.unwrap().unwrap();
    form.finish_tracked_policy_write_ok(wid2, pol_applied);

    handle.detach(Some(Duration::from_millis(100))).await;
    let (srv_streaming, srv_policy) = server_task.await.unwrap();
    assert_eq!(srv_streaming.desktop_sharpen_pct, 54);
    assert_eq!(
        srv_streaming.audio_output,
        AudioOutputMode::Hmd,
        "200ms 防抖窗口内到达的 audio_output=Hmd 必须在下发前并入，绝不可被覆盖回 Pc"
    );
    assert_eq!(
        srv_policy,
        (false, true, false),
        "立即提交连接策略前必须先并入最新快照中的 confirm_wireless_connect=false"
    );
}
