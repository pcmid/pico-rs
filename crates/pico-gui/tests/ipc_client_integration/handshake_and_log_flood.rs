use std::time::Duration;

use bytes::BytesMut;
use pico_gui::ipc_client::{ControlClientConfig, ControlClientError, ControlIpcClient};
use pico_ipc::control::{
    AuthorizedSessionView, ConnectionStateView, ControlClientMessage, ControlCommand,
    ControlHandshakeAck, ControlServerMessage, DaemonStateView, DiagnosticFrame,
    DiagnosticLogEntry, DiagnosticLogLevel, OpenXrRuntimeActivationView, OpenXrRuntimeChoice,
    PendingConfirmView, StreamingSettings, TrackingTelemetryView,
};
use pico_ipc::time::WallUnixMs;
use pico_ipc::version::negotiate_version;
use tokio::net::UnixListener;

use crate::harness::{recv_client_msg, send_server_msg, wait_until_connected};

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
