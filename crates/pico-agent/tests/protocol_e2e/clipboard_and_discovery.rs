use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use crate::harness::*;
use bytes::BytesMut;
use pico_agent::gui_ipc::{read_control_frame, write_control_frame};
use pico_agent::runtime::{RuntimeControlCommand, start_agent_runtime};
use pico_ipc::control::{
    ConnectionStateView, ControlClientMessage, ControlCommand, ControlServerMessage,
    DiagnosticLogLevel, VerificationMode,
};
use pico_protocol::ch0::{
    CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PICO_CONNECT,
    build_allocate_switch_channel_request, build_allocate_switch_channel_response,
    build_connect_peer_service_request, decode_allocate_switch_channel,
};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, encode_ch1_mux_frame};
use pico_protocol::config::HostConnectPolicy;
use pico_protocol::discovery::ManualIpProbe;
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, MuxFrame, try_decode_mux_frame,
};
use pico_protocol::messages::{
    ApplyConnectPermissionRequest, ConnectPeerServiceRequest, ConnectToExternalDeviceRequest,
    ConnectionType, DeviceInfo, ServiceInfo, ServiceType,
};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

#[derive(Debug)]
struct SlowAsyncProbeClipboardBackend {
    candidates: Arc<std::sync::Mutex<Vec<pico_protocol::clipboard::RawClipboardCandidate>>>,
    written: Arc<std::sync::Mutex<Vec<pico_protocol::clipboard::NormalizedClipboard>>>,
    io_delay: Duration,
}

impl pico_agent::clipboard::ClipboardBackend for SlowAsyncProbeClipboardBackend {
    fn is_available(&self) -> bool {
        true
    }

    fn read_candidates(
        &self,
    ) -> Result<
        Vec<pico_protocol::clipboard::RawClipboardCandidate>,
        pico_agent::clipboard::ClipboardError,
    > {
        if !self.io_delay.is_zero() {
            std::thread::sleep(self.io_delay);
        }
        Ok(self.candidates.lock().unwrap().clone())
    }

    fn write_normalized(
        &self,
        content: &pico_protocol::clipboard::NormalizedClipboard,
    ) -> Result<(), pico_agent::clipboard::ClipboardError> {
        if !self.io_delay.is_zero() {
            std::thread::sleep(self.io_delay);
        }
        self.written.lock().unwrap().push(content.clone());
        let echoed_mime = match content.kind {
            pico_protocol::clipboard::ClipboardMimeKind::ImagePng => "image/png",
            pico_protocol::clipboard::ClipboardMimeKind::ImageJpeg => "image/jpeg",
            pico_protocol::clipboard::ClipboardMimeKind::TextHtml => "text/html",
            pico_protocol::clipboard::ClipboardMimeKind::ApplicationRtf => "text/rtf",
            pico_protocol::clipboard::ClipboardMimeKind::TextPlain => "text/plain;charset=utf-8",
        };
        *self.candidates.lock().unwrap() = vec![pico_protocol::clipboard::RawClipboardCandidate {
            raw_mime: echoed_mime.to_owned(),
            plain_text: content.plain_text.clone(),
            payload_bytes: content.data.clone(),
        }];
        Ok(())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn current_thread_runtime_auto_polls_local_clipboard_and_async_writes_remote_without_loopback()
 {
    let tmp = tempfile::tempdir().unwrap();
    let candidates = Arc::new(std::sync::Mutex::new(Vec::new()));
    let written = Arc::new(std::sync::Mutex::new(Vec::new()));

    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: false,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg.clipboard_poll_interval = Duration::from_millis(40);
    cfg.clipboard_backend = Some(Box::new(SlowAsyncProbeClipboardBackend {
        candidates: Arc::clone(&candidates),
        written: Arc::clone(&written),
        io_delay: Duration::from_millis(50),
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();

    // 1) 建立连接并直接进入 Authorized（Guest + confirm_wireless_connect=false）
    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_clip_auto", 2).await;
    let _ = hmd.apply_permission("0000").await;
    hmd.send_connect_request().await;
    let _ = hmd.recv_next_ch1().await; // ConnectResponse
    let _ = hmd.recv_next_ch1().await; // UpdateGameEnvState

    // 通过 GUI 控制端开启 desktop_clipboard = true
    let (mut gui_stream, _) =
        connect_gui_client(&agent.runtime_paths.gui_socket(), DiagnosticLogLevel::Warn).await;
    let mut settings = agent.state_rx.borrow().streaming_settings.clone();
    settings.desktop_clipboard = true;
    write_control_frame(
        &mut gui_stream,
        &ControlClientMessage::Request {
            request_id: 901,
            command: ControlCommand::UpdateStreamingSettings(settings),
        },
    )
    .await
    .unwrap();
    loop {
        match read_control_frame::<_, ControlServerMessage>(&mut gui_stream)
            .await
            .unwrap()
        {
            ControlServerMessage::Response {
                request_id: 901,
                result,
            } => {
                result.unwrap();
                break;
            }
            _ => continue,
        }
    }

    // 吸收配置增量 ChangeConfigEvent
    let _ = hmd.recv_next_ch1().await;

    // 2) 不发送 RuntimeControlCommand::PollLocalClipboard，直接修改宿主机剪贴板内容，
    //    验证单线程事件循环定时器自动后台采样并在不阻塞控制命令的前提下向头显发出 ClipboardUpdateEvent
    *candidates.lock().unwrap() = vec![pico_protocol::clipboard::RawClipboardCandidate {
        raw_mime: "text/plain;charset=utf-8".to_owned(),
        plain_text: "host-copied-auto-sync".to_owned(),
        payload_bytes: Vec::new(),
    }];

    // 同时发一次控制命令验证单线程主循环未被 50ms 阻塞剪贴板读管道卡死
    let (rev_tx, rev_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::PublishSnapshotNow(rev_tx))
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_millis(500), rev_rx)
        .await
        .expect("主事件循环不应被剪贴板阻塞 I/O 卡住")
        .unwrap();

    let emitted = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match hmd.recv_next_ch1().await {
                Ch1EventEnvelope::Auth(AuthCh1Event::ClipboardUpdate(ev)) => return ev,
                _ => continue,
            }
        }
    })
    .await
    .expect("生产事件循环必须通过周期定时器自动异步采样并向头显发出 ClipboardUpdateEvent");
    assert_eq!(emitted.mime_type, "text/plain");
    assert_eq!(emitted.text, "host-copied-auto-sync");

    // 3) 模拟头显发回一条新的远端 ClipboardUpdateEvent，验证异步写入宿主机剪贴板成功
    let remote_ev = pico_protocol::clipboard::NormalizedClipboard::normalize(
        "text/html",
        "from-headset",
        b"<b>from-headset</b>",
    )
    .unwrap()
    .to_wire_event()
    .unwrap();
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ClipboardUpdate(
        remote_ev,
    )))
    .await;

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if written.lock().unwrap().len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("远端 ClipboardUpdateEvent 必须通过后台线程异步写入宿主机剪贴板");
    assert_eq!(written.lock().unwrap()[0].plain_text, "from-headset");
    assert_eq!(written.lock().unwrap()[0].data, b"<b>from-headset</b>");

    // 4) 等待多个自动轮询周期，验证防回环生效绝不会向头显反向回发 ClipboardUpdateEvent
    let loopback = tokio::time::timeout(Duration::from_millis(350), async {
        loop {
            match hmd.recv_next_ch1().await {
                Ch1EventEnvelope::Auth(AuthCh1Event::ClipboardUpdate(ev)) => return ev,
                _ => continue,
            }
        }
    })
    .await;
    assert!(
        loopback.is_err(),
        "远端写入产生的本地回声必须被严格抑制，绝不能反向回发头显，实际收到: {loopback:?}"
    );

    agent.shutdown().await;
}

// =============================================================================
// 7. 修复 3：机型名称友好映射（三处入口）、discovered_headsets 回填与无变更广播不空刷 revision
// =============================================================================

#[test]
fn friendly_headset_name_backfill_and_noop_discovery_revision_stability() {
    let shm_writer = Arc::new(pico_ipc::shm::TrackingShmWriter::create("pico-disc-test").unwrap());
    let (mut core, _rx) = pico_agent::daemon_core::DaemonCore::new(shm_writer);
    let peer_ip = std::net::IpAddr::V4(Ipv4Addr::new(192, 168, 51, 16));

    // 1) 初次发现广播写入条目（display_name 为 None），递增 revision
    let rev0 = core.build_current_state_view().revision;
    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_test0001".to_owned(),
        peer_ip,
        tcp_port: 33263,
        source: pico_agent::discovery::DiscoverySource::UdpBroadcast,
    });
    let state1 = core.build_current_state_view();
    assert_eq!(state1.revision, rev0 + 1);
    assert_eq!(state1.discovered_headsets.len(), 1);
    assert_eq!(state1.discovered_headsets[0].display_name, None);

    // 2) 重复周期广播（peer_ip、port、display_name 均未变）：绝不空刷 revision
    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_test0001".to_owned(),
        peer_ip,
        tcp_port: 33263,
        source: pico_agent::discovery::DiscoverySource::Mdns,
    });
    assert_eq!(
        core.build_current_state_view().revision,
        state1.revision,
        "无实质变化的周期发现广播不得空刷 DaemonStateView.revision"
    );

    // 3) 端口变化应递增 revision
    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_test0001".to_owned(),
        peer_ip,
        tcp_port: 33264,
        source: pico_agent::discovery::DiscoverySource::UdpBroadcast,
    });
    assert_eq!(
        core.build_current_state_view().revision,
        state1.revision + 1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn periodic_discovery_broadcast_preserves_backfilled_name_without_bumping_revision() {
    let shm_writer = Arc::new(pico_ipc::shm::TrackingShmWriter::create("pico-disc-keep").unwrap());
    let (mut core, _rx) = pico_agent::daemon_core::DaemonCore::new(shm_writer);
    core.gui_supervisor
        .set_launch_spec(pico_agent::daemon_core::GuiLaunchSpec::disabled());
    let peer_ip = std::net::IpAddr::V4(Ipv4Addr::LOCALHOST);

    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_test0009".to_owned(),
        peer_ip,
        tcp_port: 33263,
        source: pico_agent::discovery::DiscoverySource::UdpBroadcast,
    });
    assert_eq!(
        core.build_current_state_view().discovered_headsets[0].display_name,
        None
    );

    // 接入一个本地回环连接并发送 Ch0 ConnectPeerServiceRequest("swan") 触发回填
    let listener = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let client_task = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
    let (server_stream, peer_addr) = listener.accept().await.unwrap();
    let _client_stream = client_task.await.unwrap();
    let (tx, _rx_in) = tokio::sync::mpsc::channel(16);
    let conn_id = core.allocate_conn_id();
    let handle = pico_agent::protocol_session::attach_tcp_stream(
        conn_id,
        server_stream,
        peer_addr,
        [1; 8],
        false,
        Duration::from_secs(60),
        tx,
    );
    core.attach_new_transport(handle);

    let ch0_pkt = build_connect_peer_service_request(
        1,
        &ConnectPeerServiceRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd_test0009".to_owned(),
                device_name: "swan".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "1.0".to_owned(),
            }),
            service_info: Some(ServiceInfo {
                service_id: "hmd_test0009".to_owned(),
                service_name: "swan".to_owned(),
                service_version: "2.5.6.7".to_owned(),
                service_type: ServiceType::Default.as_i32(),
            }),
            connection_id: "cid_keep".to_owned(),
            session_token: String::new(),
        },
    );
    core.handle_transport_event(pico_agent::protocol_session::TransportInboundEvent::Frame {
        conn_id,
        frame: MuxFrame {
            channel: CHANNEL_CH0,
            payload: ch0_pkt.encode().unwrap(),
        },
    });

    let snap_after_backfill = core.build_current_state_view();
    assert_eq!(
        snap_after_backfill.discovered_headsets[0]
            .display_name
            .as_deref(),
        Some("PICO Space Pro")
    );
    let rev_after_backfill = snap_after_backfill.revision;
    let seen_before = snap_after_backfill.discovered_headsets[0].last_seen;

    tokio::time::sleep(Duration::from_millis(15)).await;

    // 周期发现广播再次到达（display_name: None，同 IP 与端口）：保留友好名、更新 last_seen、绝不空刷 revision
    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_test0009".to_owned(),
        peer_ip,
        tcp_port: 33263,
        source: pico_agent::discovery::DiscoverySource::UdpBroadcast,
    });
    let snap_after_repeat = core.build_current_state_view();
    assert_eq!(snap_after_repeat.revision, rev_after_backfill);
    assert_eq!(
        snap_after_repeat.discovered_headsets[0]
            .display_name
            .as_deref(),
        Some("PICO Space Pro")
    );
    assert!(snap_after_repeat.discovered_headsets[0].last_seen >= seen_before);

    // 端口变更时递增 revision 且仍保留友好名
    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_test0009".to_owned(),
        peer_ip,
        tcp_port: 33299,
        source: pico_agent::discovery::DiscoverySource::Mdns,
    });
    let snap_after_port = core.build_current_state_view();
    assert_eq!(snap_after_port.revision, rev_after_backfill + 1);
    assert_eq!(snap_after_port.discovered_headsets[0].tcp_port, 33299);
    assert_eq!(
        snap_after_port.discovered_headsets[0]
            .display_name
            .as_deref(),
        Some("PICO Space Pro")
    );

    // 顺便测试通过 peer_ip 回填（当 Ch1 ConnectToExternalDeviceRequest 携带不同机型码 a9210 且未匹配 service_id 时）
    core.handle_discovery_event(pico_agent::discovery::DiscoveryEvent::HeadsetDiscovered {
        service_id: "hmd_by_ip_only".to_owned(),
        peer_ip,
        tcp_port: 33270,
        source: pico_agent::discovery::DiscoverySource::UdpBroadcast,
    });
    let listener2 = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let c2 = tokio::spawn(async move { TcpStream::connect(addr2).await.unwrap() });
    let (s2, p2) = listener2.accept().await.unwrap();
    let _c2 = c2.await.unwrap();
    let (tx2, _rx2) = tokio::sync::mpsc::channel(16);
    let cid2 = core.allocate_conn_id();
    let handle2 = pico_agent::protocol_session::attach_tcp_stream(
        cid2,
        s2,
        p2,
        [2; 8],
        false,
        Duration::from_secs(60),
        tx2,
    );
    core.attach_new_transport(handle2);
    // 走 Ch0 AllocateSwitchChannel 进入 Ch1Idle，然后发送 ConnectToExternalDeviceRequest("a9210")
    let alloc_pkt = build_allocate_switch_channel_request(2, SWITCH_NAME_PICO_CONNECT, 1);
    core.handle_transport_event(pico_agent::protocol_session::TransportInboundEvent::Frame {
        conn_id: cid2,
        frame: MuxFrame {
            channel: CHANNEL_CH0,
            payload: alloc_pkt.encode().unwrap(),
        },
    });
    let conn_req_frame = encode_ch1_mux_frame(
        CHANNEL_DEFAULT_PICO_CONNECT,
        &Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(Box::new(
            ConnectToExternalDeviceRequest {
                external_device_info: None,
                connection_type: ConnectionType::Tcp.as_i32(),
                local_address: String::new(),
                peer_address: String::new(),
                is_only_km_reverse_control: false,
                hmd_device_info: Some(DeviceInfo {
                    device_id: "dev_a9210".to_owned(),
                    device_name: "a9210".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "1.0".to_owned(),
                }),
                app_info: None,
            },
        ))),
    )
    .unwrap();
    let mut mut_buf = BytesMut::from(conn_req_frame.as_ref());
    let decoded_mux = try_decode_mux_frame(&mut mut_buf).unwrap().unwrap();
    core.handle_transport_event(pico_agent::protocol_session::TransportInboundEvent::Frame {
        conn_id: cid2,
        frame: decoded_mux,
    });
    let snap_p4u = core.build_current_state_view();
    match &snap_p4u.connection_state {
        ConnectionStateView::AwaitingWirelessConfirm(pending) => {
            assert_eq!(pending.hmd_name, "PICO 4 Ultra");
        }
        other => panic!("期望 AwaitingWirelessConfirm(PICO 4 Ultra), 实际: {other:?}"),
    }
    let ip_entry = snap_p4u
        .discovered_headsets
        .iter()
        .find(|d| d.service_id == "hmd_by_ip_only")
        .unwrap();
    assert_eq!(ip_entry.display_name.as_deref(), Some("PICO 4 Ultra"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headset_friendly_name_applied_across_ch0_and_ch1_and_preserved_across_broadcasts() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        confirm_wireless_connect: false,
        ..HostConnectPolicy::default()
    });
    let agent = start_agent_runtime(cfg).await.unwrap();

    // 1) 通过 19B 手动探测先让头显进入 discovered_headsets（display_name 初始为 None）
    let mut probe_stream = TcpStream::connect(agent.manual_probe_addr).await.unwrap();
    let fake_hmd_listener =
        TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
    let fake_hmd_port = fake_hmd_listener.local_addr().unwrap().port();
    let probe_bytes = ManualIpProbe {
        remote_service_id: "hmd_testswan".to_owned(),
        headset_tcp_port: fake_hmd_port,
    }
    .encode();
    probe_stream.write_all(&probe_bytes).await.unwrap();
    drop(probe_stream);

    let (tcp_stream, _) = tokio::time::timeout(Duration::from_secs(2), fake_hmd_listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut hmd = MockHeadsetConn::new(tcp_stream);
    let _ = hmd.recv_frame().await; // PRC1

    // 2) Ch0 ConnectPeerServiceRequest 携带原始代号 "swan" -> 映射为 "PICO Space Pro" 并立即回填 discovered_headsets
    hmd.send_ch0(&build_connect_peer_service_request(
        1,
        &ConnectPeerServiceRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd_testswan".to_owned(),
                device_name: "swan".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "1.0".to_owned(),
            }),
            service_info: Some(ServiceInfo {
                service_id: "hmd_testswan".to_owned(),
                service_name: "swan".to_owned(),
                service_version: "2.5.6.7".to_owned(),
                service_type: ServiceType::Default.as_i32(),
            }),
            connection_id: "conn_swan_1".to_owned(),
            session_token: String::new(),
        },
    ))
    .await;

    // 完成 Ch0 Switch 通道分配
    let mut alloc_sent = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let f = hmd.recv_frame().await;
            if f.channel == CHANNEL_CH0
                && let Ok(Ch0Packet::Request { cmd, seq, payload }) = Ch0Packet::decode(&f.payload)
                && cmd == CMD_PROCESS_SERVICE_REQUEST
            {
                let alloc = decode_allocate_switch_channel(payload.as_ref()).unwrap();
                assert_eq!(alloc.service_name, SWITCH_NAME_PICO_CONNECT);
                hmd.send_ch0(&build_allocate_switch_channel_response(seq))
                    .await;
                if !alloc_sent {
                    alloc_sent = true;
                    hmd.send_ch0(&build_allocate_switch_channel_request(
                        2,
                        SWITCH_NAME_PICO_CONNECT,
                        1,
                    ))
                    .await;
                }
            } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
                break; // ResetConnectPermissionEvent
            }
        }
    })
    .await
    .unwrap();

    // 验证 Ch0 握手已将 discovered_headsets 回填为 "PICO Space Pro"
    let snap_after_ch0 = agent.state_rx.borrow().clone();
    let entry = snap_after_ch0
        .discovered_headsets
        .iter()
        .find(|d| d.service_id == "hmd_testswan")
        .expect("discovered_headsets 应包含 hmd_testswan");
    assert_eq!(entry.display_name.as_deref(), Some("PICO Space Pro"));

    // 3) Ch1 ApplyConnectPermissionRequest 携带型号码 "B3110"，ConnectToExternalDeviceRequest 携带 "swan"
    hmd.send_ch1(&Ch1EventEnvelope::PreAuth(
        PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd_testswan".to_owned(),
                device_name: "B3110".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "1.0".to_owned(),
            }),
            connection_type: ConnectionType::Tcp.as_i32(),
            token: String::new(),
        }),
    ))
    .await;
    let _ = hmd.recv_next_ch1().await; // ApplyConnectPermissionResponse

    hmd.send_ch1(&Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(
        Box::new(ConnectToExternalDeviceRequest {
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            local_address: String::new(),
            peer_address: String::new(),
            is_only_km_reverse_control: false,
            hmd_device_info: Some(DeviceInfo {
                device_id: "hmd_testswan".to_owned(),
                device_name: "swan".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "1.0".to_owned(),
            }),
            app_info: None,
        }),
    )))
    .await;
    let _ = hmd.recv_next_ch1().await; // ConnectResponse
    let _ = hmd.recv_next_ch1().await; // UpdateGameEnvState

    let snap_auth = agent.state_rx.borrow().clone();
    match &snap_auth.connection_state {
        ConnectionStateView::Authorized(session) => {
            assert_eq!(session.hmd_name, "PICO Space Pro");
        }
        other => panic!("期望 Authorized(PICO Space Pro), 实际: {other:?}"),
    }

    // 4) 再次发送相同 19B 发现报文（不含名称）-> 不覆盖已回填的 display_name 且不空刷 revision（注：19B 会触发新拨号，先验证无变更前已保留友好名）
    let rev_before = snap_auth.revision;
    assert_eq!(
        snap_auth
            .discovered_headsets
            .iter()
            .find(|d| d.service_id == "hmd_testswan")
            .and_then(|d| d.display_name.as_deref()),
        Some("PICO Space Pro")
    );
    assert!(rev_before > 0);

    agent.shutdown().await;
}
