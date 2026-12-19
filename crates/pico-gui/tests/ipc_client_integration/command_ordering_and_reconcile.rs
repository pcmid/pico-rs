use std::time::Duration;

use bytes::BytesMut;
use pico_gui::ipc_client::{
    ControlClientConfig, ControlIpcClient, blocking_shutdown_agent_with_timeout,
};
use pico_ipc::control::{
    ControlClientMessage, ControlCommand, ControlHandshakeAck, ControlServerMessage,
    DaemonStateView, StreamingSettings,
};
use pico_ipc::version::negotiate_version;
use tokio::net::UnixListener;

use crate::harness::{recv_client_msg, send_server_msg, wait_until_connected};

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
