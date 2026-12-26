use std::sync::atomic::{AtomicBool, Ordering};

use bytes::BytesMut;
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch1::{Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event};
use pico_protocol::frame::try_decode_mux_frame;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::connection_slot::{AuthorizedSession, ConnectionSlot};
use crate::protocol_session::{TransportInboundEvent, attach_tcp_stream};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn graceful_shutdown_drains_retiring_worker_before_flushing_and_closing_tcp() {
    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!(
            "pico-runtime-shutdown-test-{}",
            std::process::id()
        ))
        .expect("create test tracking shm"),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local test tcp listener");
    let addr = listener.local_addr().expect("listener local addr");

    let client_fut = TcpStream::connect(addr);
    let accept_fut = listener.accept();
    let (client_res, accept_res) = tokio::join!(client_fut, accept_fut);
    let mut peer_stream = client_res.expect("connect test tcp client");
    let (server_stream, peer_addr) = accept_res.expect("accept test tcp server");

    let conn_id = core.allocate_conn_id();
    let (inbound_tx, _inbound_rx) = mpsc::channel::<TransportInboundEvent>(16);
    let transport = attach_tcp_stream(
        conn_id,
        server_stream,
        peer_addr,
        [0x11; 8],
        false,
        Duration::from_secs(60),
        inbound_tx,
    );
    let worker_outbound_tx = transport
        .clone_media_sender()
        .expect("active transport should expose media_tx clone");

    core.attach_new_transport(transport);
    core.channel_table
        .register_switch_control(1, &[2])
        .expect("register ch1 switch control");
    let grant = core.media_gate.grant();
    let session = AuthorizedSession::new(
        "Test HMD".to_owned(),
        peer_addr.ip().to_string(),
        grant,
        Arc::clone(&shm_writer),
    );
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    // 模拟退休推流线程在 150ms（大于 flush_and_close 的 100ms 超时）后才退出并释放 outbound_tx 克隆；
    // 若停服顺序错误地先调用 flush_and_close(100ms)，writer_task 会在 ~100ms 被强行 abort（此时 worker 仍未退出）。
    let worker_exited = Arc::new(AtomicBool::new(false));
    let worker_exited_bg = Arc::clone(&worker_exited);
    let worker_handle = std::thread::Builder::new()
        .name("test-retiring-stream-worker".to_owned())
        .spawn(move || {
            let _held_outbound_tx = worker_outbound_tx;
            std::thread::sleep(Duration::from_millis(150));
            worker_exited_bg.store(true, Ordering::Release);
        })
        .expect("spawn retiring worker thread");
    core.push_retiring_worker_for_test(worker_handle);

    let worker_exited_reader = Arc::clone(&worker_exited);
    let peer_reader = tokio::spawn(async move {
        let mut raw = Vec::new();
        peer_stream
            .read_to_end(&mut raw)
            .await
            .expect("peer should read tail frames and clean TCP EOF");
        let saw_worker_exited_at_eof = worker_exited_reader.load(Ordering::Acquire);
        (raw, saw_worker_exited_at_eof)
    });

    graceful_shutdown_core_transport(&mut core).await;

    let (raw_bytes, saw_worker_exited_at_eof) =
        tokio::time::timeout(Duration::from_secs(3), peer_reader)
            .await
            .expect("peer should observe clean TCP EOF without hanging")
            .expect("peer reader task panicked");

    assert!(
        saw_worker_exited_at_eof,
        "graceful shutdown must wait for retiring workers to drop outbound_tx clones before flush_and_close closes TCP"
    );
    assert!(
        !raw_bytes.is_empty(),
        "peer must receive queued disconnect tail packet before TCP EOF"
    );

    let mut buf = BytesMut::from(raw_bytes.as_slice());
    let mut saw_disconnect_event = false;
    while let Some(mux) = try_decode_mux_frame(&mut buf).expect("decode tail mux frame") {
        if mux.channel == 1
            && let Ok(Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(_))) =
                decode_ch1_event(&mux.payload)
        {
            saw_disconnect_event = true;
        }
    }
    assert!(
        buf.is_empty(),
        "tail TCP stream must contain complete mux frames"
    );
    assert!(
        saw_disconnect_event,
        "peer must receive complete DisconnectRequest tail packet before clean EOF"
    );
}

#[derive(Debug)]
struct NullTestAudioBackend;
impl crate::audio::AudioIoBackend for NullTestAudioBackend {
    fn is_available(&self) -> bool {
        false
    }
    fn stop_streams(&mut self) {}
}

#[derive(Debug)]
struct NullTestClipboardBackend;
impl crate::clipboard::ClipboardBackend for NullTestClipboardBackend {
    fn is_available(&self) -> bool {
        false
    }
    fn read_candidates(
        &self,
    ) -> Result<
        Vec<pico_protocol::clipboard::RawClipboardCandidate>,
        crate::clipboard::ClipboardError,
    > {
        Ok(Vec::new())
    }
    fn write_normalized(
        &self,
        _normalized: &pico_protocol::clipboard::NormalizedClipboard,
    ) -> Result<(), crate::clipboard::ClipboardError> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_manual_dial_timeout_and_cancellation_do_not_stall_daemon_core_event_loop() {
    use pico_ipc::control::{
        ControlClientMessage, ControlCommand, ControlHandshake, ControlServerMessage,
        DiagnosticLogLevel, encode_control_frame, try_decode_control_frame,
    };
    use pico_ipc::version::IpcVersion;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    let tmp = tempfile::tempdir().expect("create temp runtime dir");
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("run"));
    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_auto_virtual_display_probe = false;
    cfg.enable_host_input_capture = false;
    cfg.gui_launch_spec = crate::daemon_core::GuiLaunchSpec::disabled();
    cfg.host_capabilities_override = Some(HostCapabilities::default());
    cfg.audio_backend = Some(Box::new(NullTestAudioBackend));
    cfg.clipboard_backend = Some(Box::new(NullTestClipboardBackend));
    cfg.shm_name = format!("pico-dial-nonblock-test-{}", std::process::id());
    cfg.dial_timeout = Duration::from_millis(220);
    cfg.simulate_unresponsive_dial = true;

    let handle = start_agent_runtime(cfg)
        .await
        .expect("start isolated agent runtime");

    async fn connect_gui_client(sock: &std::path::Path) -> (UnixStream, BytesMut) {
        let mut stream = UnixStream::connect(sock).await.expect("connect gui.sock");
        let hs = encode_control_frame(&ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }))
        .unwrap();
        stream.write_all(&hs).await.unwrap();
        let mut buf = BytesMut::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = stream.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&tmp[..n]);
            if let Some(msg) = try_decode_control_frame::<ControlServerMessage>(&mut buf).unwrap()
                && matches!(msg, ControlServerMessage::HandshakeAck(_))
            {
                break;
            }
        }
        (stream, buf)
    }

    async fn read_response(
        stream: &mut UnixStream,
        buf: &mut BytesMut,
        expected_req_id: u64,
    ) -> Result<(), String> {
        let mut tmp = [0u8; 4096];
        loop {
            while let Some(msg) = try_decode_control_frame::<ControlServerMessage>(buf).unwrap() {
                if let ControlServerMessage::Response { request_id, result } = msg
                    && request_id == expected_req_id
                {
                    return result;
                }
            }
            let n = stream.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&tmp[..n]);
        }
    }

    let (mut gui1, mut buf1) = connect_gui_client(&runtime_paths.gui_socket()).await;
    let (mut gui2, mut buf2) = connect_gui_client(&runtime_paths.gui_socket()).await;

    // 1) 发起对无响应端点 (:1) 的手动拨号（耗时 ~220ms）；验证拨号在途期间 `DaemonCore` 主循环与第二个 GUI 客户端毫秒级响应！
    let t0 = Instant::now();
    let req1 = encode_control_frame(&ControlClientMessage::Request {
        request_id: 101,
        command: ControlCommand::ConnectManualPeer {
            peer_ip: "127.0.0.1".to_owned(),
            peer_port: Some(1),
        },
    })
    .unwrap();
    gui1.write_all(&req1).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let t_ping = Instant::now();
    let (snap_tx, snap_rx) = oneshot::channel();
    handle
        .control_tx
        .send(RuntimeControlCommand::PublishSnapshotNow(snap_tx))
        .await
        .unwrap();
    let _rev = tokio::time::timeout(Duration::from_millis(80), snap_rx)
        .await
        .expect("DaemonCore event loop must NOT stall while background dial is in flight")
        .unwrap();
    assert!(
        t_ping.elapsed() < Duration::from_millis(80),
        "control command took {:?} while dial was in flight",
        t_ping.elapsed()
    );

    // 第二个 GUI 客户端在拨号在途期间发送 SetLogLevel 请求同样立即返回成功。
    let req_fast = encode_control_frame(&ControlClientMessage::Request {
        request_id: 202,
        command: ControlCommand::SetLogLevel {
            min_level: DiagnosticLogLevel::Info,
        },
    })
    .unwrap();
    gui2.write_all(&req_fast).await.unwrap();
    let fast_res = tokio::time::timeout(
        Duration::from_millis(80),
        read_response(&mut gui2, &mut buf2, 202),
    )
    .await
    .expect("second GUI client must receive response while dial 1 is still pending");
    assert!(fast_res.is_ok());

    // 拨号 1 在 ~220ms 超时后干净返回 TimedOut 错误。
    let res1 = tokio::time::timeout(
        Duration::from_secs(2),
        read_response(&mut gui1, &mut buf1, 101),
    )
    .await
    .expect("dial 1 must complete after dial_timeout");
    let err1 = res1.expect_err("unresponsive dial must time out");
    assert!(
        err1.contains("timed out") || err1.contains("failed to connect"),
        "unexpected timeout error: {err1}"
    );
    assert!(t0.elapsed() >= Duration::from_millis(180));

    // 2) 再次发起无响应拨号 (:1)，随后立即由 gui2 发起指向真实监听端口的新拨号，验证旧拨号立即被取消、新拨号成功建连！
    let headset_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let headset_port = headset_listener.local_addr().unwrap().port();

    let req_stale = encode_control_frame(&ControlClientMessage::Request {
        request_id: 103,
        command: ControlCommand::ConnectManualPeer {
            peer_ip: "127.0.0.1".to_owned(),
            peer_port: Some(1),
        },
    })
    .unwrap();
    gui1.write_all(&req_stale).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let req_live = encode_control_frame(&ControlClientMessage::Request {
        request_id: 204,
        command: ControlCommand::ConnectManualPeer {
            peer_ip: "127.0.0.1".to_owned(),
            peer_port: Some(headset_port),
        },
    })
    .unwrap();
    gui2.write_all(&req_live).await.unwrap();

    let (cancelled_res, live_res, accepted_res) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(1),
            read_response(&mut gui1, &mut buf1, 103)
        ),
        tokio::time::timeout(
            Duration::from_secs(1),
            read_response(&mut gui2, &mut buf2, 204)
        ),
        tokio::time::timeout(Duration::from_secs(1), headset_listener.accept()),
    );
    let cancelled_err = cancelled_res
        .unwrap()
        .expect_err("superseded dial must return cancelled error");
    assert!(
        cancelled_err.contains("cancelled") || cancelled_err.contains("superseded"),
        "unexpected cancel message: {cancelled_err}"
    );
    live_res.unwrap().expect("newer live dial must succeed");
    let _accepted = accepted_res
        .unwrap()
        .expect("headset listener must accept newer dial");

    handle.shutdown().await;
}
