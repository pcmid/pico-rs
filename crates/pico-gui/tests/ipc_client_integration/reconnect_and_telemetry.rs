use std::time::Duration;

use bytes::BytesMut;
use pico_gui::ipc_client::{ControlClientConfig, ControlClientError, ControlIpcClient};
use pico_gui::state::{LogSubscriptionController, NavPage, SystemDiagSubTab};
use pico_ipc::control::{
    ControlClientMessage, ControlCommand, ControlHandshakeAck, ControlServerMessage,
    DaemonStateView, DiagnosticFrame, DiagnosticLogLevel, TrackingTelemetryView,
};
use pico_ipc::time::WallUnixMs;
use pico_ipc::version::negotiate_version;
use tokio::net::UnixListener;
use tokio::sync::mpsc;

use crate::harness::{recv_client_msg, send_server_msg, wait_until_connected, wait_until_offline};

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
