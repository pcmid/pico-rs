use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::harness::*;
use pico_agent::audio::AUDIO_PCM_10MS_BYTES;
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::gui_ipc::write_control_frame;
use pico_agent::runtime::{RuntimeControlCommand, start_agent_runtime};
use pico_agent::tray::{KsniTrayBackend, PicoAgentKsniTray, TrayBackend, TrayMenuSnapshot};
use pico_ipc::control::{
    ConnectionStateView, ControlClientMessage, ControlCommand, DiagnosticLogLevel, VerificationMode,
};
use pico_ipc::shm::TrackingShmReader;
use pico_ipc::time::MonotonicNs;
use pico_protocol::ch0::{
    CMD_CLOCK_SYNC, CMD_KEEP_ALIVE, Ch0Packet, build_clock_sync_response, build_keep_alive_response,
};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event};
use pico_protocol::config::HostConnectPolicy;
use pico_protocol::discovery::ManualIpProbe;
use pico_protocol::frame::{CHANNEL_CH0, CHANNEL_PREAMBLE, Prc1Preamble, encode_mux_frame_bytes};
use pico_protocol::messages::{
    CancelWifiConnectConfirmRequest, ChangeConfigEvent, ClockSyncRequest, ConnectionType,
    DisconnectFromPeerDeviceRequest, KeepAliveMessage, PchActiveEvent, PicoConnectState,
    RESULT_CODE_INVALID_PEER_CONNECT_STATE,
};
use prost::Message;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_headset_manual_probe_ch0_gate_auth_audio_confirm_reject_and_keepalive() {
    let tmp = tempfile::tempdir().unwrap();
    let virtual_mic_writes = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let tray_history = Arc::new(Mutex::new(Vec::<TrayMenuSnapshot>::new()));

    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: true,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg.wireless_confirm_timeout = Duration::from_secs(30);
    cfg.audio_backend = Some(Box::new(MockAudioBackend {
        virtual_mic_writes: Arc::clone(&virtual_mic_writes),
        stop_count: Arc::new(Mutex::new(0)),
    }));
    cfg.tray_backend = Some(Box::new(MockTrayBackend {
        history: Arc::clone(&tray_history),
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();

    // 1. 模拟头显监听反向 TCP 端口，并向 agent 的 manual_probe 端口发送 19 字节探测报文
    let hmd_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hmd_port = hmd_listener.local_addr().unwrap().port();
    let probe = ManualIpProbe::new("hmd_vKFJGVOr", hmd_port).unwrap();
    let mut probe_stream = TcpStream::connect(agent.manual_probe_addr).await.unwrap();
    probe_stream.write_all(&probe.encode()).await.unwrap();
    drop(probe_stream);

    // 2. 接受 agent 反向 TCP 拨号，首帧必须为 17 字节 PRC1 前导帧
    let (hmd_tcp, _) = tokio::time::timeout(Duration::from_secs(3), hmd_listener.accept())
        .await
        .expect("等待 agent 反向 TCP 拨号超时")
        .unwrap();
    let mut hmd = MockHeadsetConn::new(hmd_tcp);
    let first_frame = hmd.recv_frame().await;
    assert_eq!(first_frame.channel, CHANNEL_PREAMBLE);
    let _prc1 = Prc1Preamble::decode_from_mux(&first_frame).unwrap();

    // 3. Ch0 握手完成前发送非 Ch0 且非 PRC1 的帧（ch=1, ch=2, ch=3）必须严格丢弃
    for bad_ch in [1u8, 2u8, 3u8] {
        let bogus = encode_mux_frame_bytes(bad_ch, b"unregistered_payload").unwrap();
        hmd.send_bytes(&bogus).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QuerySecurityStats(tx))
        .await
        .unwrap();
    let sec_stats = rx.await.unwrap();
    assert_eq!(sec_stats.dropped_unregistered_frames, 3);

    // 4. 完成 Ch0 握手（含 PDC 保留 ch=2），随后在未授权态注入 AuthCh1 与上下行音频，必须全部拦截
    hmd.complete_ch0_handshake("hmd_vKFJGVOr", 2).await;

    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
        PchActiveEvent {
            active: true,
            show_cursor: false,
        },
    )))
    .await;
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: r#"{"game":{"asw":true}}"#.to_owned(),
        },
    )))
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QuerySecurityStats(tx))
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap().blocked_unauth_ch1_events, 2);
    assert!(!agent.state_rx.borrow().streaming_settings.game_asw);

    // 未授权态触发下行采集与入站麦克风帧：均被 MediaSessionGate / ChannelTable 拦截，绝不外发或写入虚拟麦克风
    let pcm = vec![0x55u8; AUDIO_PCM_10MS_BYTES];
    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: pcm.clone(),
            reply: tx,
        })
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap(), 0);
    hmd.send_bytes(&encode_mux_frame_bytes(3, &pcm).unwrap())
        .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(virtual_mic_writes.lock().unwrap().is_empty());

    // 5. 连入 GUI 客户端，发起访客权限与无线连接请求 -> 进入 30 秒确认期
    let (mut gui, _ack) =
        connect_gui_client(&agent.runtime_paths.gui_socket(), DiagnosticLogLevel::Warn).await;
    let perm_resp = hmd.apply_permission("1234567890123456").await;
    assert_eq!(perm_resp.result.unwrap().result_code, 0);

    hmd.send_connect_request().await;
    let mut state_rx = agent.state_rx.clone();
    let req_token = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let ConnectionStateView::AwaitingWirelessConfirm(ref p) =
                state_rx.borrow_and_update().connection_state
            {
                return p.request_token;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    // 挂起期间头显重发连接请求 -> 立即收到 0x10000404 且不带 config_json_str
    hmd.send_connect_request().await;
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(dup)) => {
            assert_eq!(
                dup.result.unwrap().result_code,
                RESULT_CODE_INVALID_PEER_CONNECT_STATE
            );
            assert_eq!(dup.state_type, PicoConnectState::Connecting.as_i32());
            assert!(dup.config_json_str.is_empty());
        }
        other => panic!("期望重复连接 0x10000404 响应, 实际收到: {other:?}"),
    }

    // 6. 确认期内主动拒绝 -> 严格发出拒绝双帧 (ConnectResponse(-1, Idle) + UpdateDeviceStateEvent(Idle))
    write_control_frame(
        &mut gui,
        &ControlClientMessage::Request {
            request_id: 101,
            command: ControlCommand::RespondWirelessConfirm {
                request_token: req_token,
                accept: false,
            },
        },
    )
    .await
    .unwrap();

    let reject_1 = hmd.recv_next_ch1().await;
    let reject_2 = hmd.recv_next_ch1().await;
    match reject_1 {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(r)) => {
            assert_eq!(r.result.unwrap().result_code, -1);
            assert_eq!(r.state_type, PicoConnectState::Idle.as_i32());
            assert!(!r.config_json_str.is_empty());
        }
        other => panic!("拒绝首帧应为 ConnectResponse(-1, Idle), 实际: {other:?}"),
    }
    match reject_2 {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(u)) => {
            assert_eq!(u.state_type, PicoConnectState::Idle.as_i32());
            assert!(!u.config_json_string.is_empty());
        }
        other => panic!("拒绝次帧应为 UpdateDeviceStateEvent(Idle), 实际: {other:?}"),
    }

    // 头显取消无线确认路径：只回 UpdateDeviceStateEvent(Idle)
    hmd.send_connect_request().await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches!(
                state_rx.borrow_and_update().connection_state,
                ConnectionStateView::AwaitingWirelessConfirm(_)
            ) {
                break;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    hmd.send_ch1(&Ch1EventEnvelope::PreAuth(
        PreAuthCh1Event::CancelWifiConnectConfirm(CancelWifiConnectConfirmRequest {
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
        }),
    ))
    .await;
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(u)) => {
            assert_eq!(u.state_type, PicoConnectState::Idle.as_i32());
        }
        other => panic!("取消无线确认应回 UpdateDeviceStateEvent(Idle), 实际: {other:?}"),
    }

    // 7. 再次发起无线连接并同意 -> 进入 Authorized，双向 48kHz 音频放行
    hmd.send_connect_request().await;
    let req_token_2 = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let ConnectionStateView::AwaitingWirelessConfirm(ref p) =
                state_rx.borrow_and_update().connection_state
            {
                return p.request_token;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    write_control_frame(
        &mut gui,
        &ControlClientMessage::Request {
            request_id: 102,
            command: ControlCommand::RespondWirelessConfirm {
                request_token: req_token_2,
                accept: true,
            },
        },
    )
    .await
    .unwrap();

    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(ok)) => {
            assert_eq!(ok.result.unwrap().result_code, 0);
            assert_eq!(ok.state_type, PicoConnectState::Connected.as_i32());
        }
        other => panic!("期望同意 ConnectResponse, 实际: {other:?}"),
    }
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(ev)) => {
            let caps = &agent.state_rx.borrow().host_capabilities.video_and_memory;
            let expected_code = if !caps.supported_codecs.is_empty() {
                0
            } else {
                -1
            };
            assert_eq!(ev.result.unwrap().result_code, expected_code);
        }
        other => panic!("期望 UpdateGameEnvStateEvent, 实际: {other:?}"),
    }

    let active_gen = agent.media_gate.current_authorized_gen();
    assert_ne!(active_gen, 0);

    // 授权后尚未协商起流前，下行采集仍保持门控静默（0 帧下发）
    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: pcm.clone(),
            reply: tx,
        })
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap(), 0);

    // 校验真实 ksni::Tray 菜单在 Authorized 态展示 IPv4:port 且断开按钮 enabled=true
    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QueryTraySnapshot(tx))
        .await
        .unwrap();
    let tray_auth = rx.await.unwrap();
    assert!(tray_auth.endpoint_label.contains("192.168.50.16:"));
    let ksni_auth = PicoAgentKsniTray::new(tray_auth.clone(), None);
    assert!(ksni_menu_disconnect_enabled(&ksni_auth));

    // 8. 头显发起应用层断开 -> 退回 Ch1Idle（媒体门禁清零、ksni 托盘断开按钮置灰，但底层 TCP 空闲保活不断开）
    hmd.send_ch1(&Ch1EventEnvelope::PreAuth(
        PreAuthCh1Event::DisconnectRequest(Box::new(DisconnectFromPeerDeviceRequest {
            hmd_device_info: None,
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            reason: None,
        })),
    ))
    .await;
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectResponse(resp)) => {
            assert_eq!(resp.result.unwrap().result_code, 0);
        }
        other => panic!("期望 DisconnectResponse, 实际: {other:?}"),
    }

    assert_eq!(agent.media_gate.current_authorized_gen(), 0);
    assert_eq!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::Ch1Idle
    );
    assert!(!agent.state_rx.borrow().disconnect_enabled);

    // 核查真实 ksni::Tray 菜单在「应用层已断开、底层 TCP 空闲保活期」置灰断开按钮 (enabled: false)
    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QueryTraySnapshot(tx))
        .await
        .unwrap();
    let tray_idle = rx.await.unwrap();
    let ksni_idle = PicoAgentKsniTray::new(tray_idle.clone(), None);
    assert!(!tray_idle.disconnect_enabled);
    assert!(
        !ksni_menu_disconnect_enabled(&ksni_idle),
        "应用层断开后的 TCP 空闲保活期，ksni 菜单的断开按钮必须置灰 (enabled: false)"
    );

    // 验证底层 TCP 在应用层断开后仍持续收发 Ch0 KeepAlive 与四时间戳 NTP ClockSync
    let ro_fd = agent.shm_writer.export_readonly_fd().unwrap();
    let shm_reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();
    let mut saw_keepalive = false;
    let mut saw_clock_sync = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !(saw_keepalive && saw_clock_sync) {
            let f = hmd.recv_frame().await;
            if f.channel != CHANNEL_CH0 {
                continue;
            }
            if let Ok(Ch0Packet::Request { cmd, seq, payload }) = Ch0Packet::decode(&f.payload) {
                if cmd == CMD_KEEP_ALIVE {
                    let req = KeepAliveMessage::decode(payload.as_ref()).unwrap();
                    hmd.send_ch0(&build_keep_alive_response(seq, &req)).await;
                    saw_keepalive = true;
                } else if cmd == CMD_CLOCK_SYNC {
                    let req = ClockSyncRequest::decode(payload.as_ref()).unwrap();
                    let t2 = MonotonicNs::now_non_negative_us().saturating_add(5_000);
                    let t3 = t2.saturating_add(50);
                    hmd.send_ch0(&build_clock_sync_response(
                        seq,
                        &pico_protocol::messages::ClockSyncResponse {
                            seq: req.seq,
                            client_send_us: req.client_send_us,
                            server_recv_us: t2,
                            server_send_us: t3,
                        },
                    ))
                    .await;
                    saw_clock_sync = true;
                }
            }
        }
    })
    .await
    .expect("应用层断开后底层 TCP 应持续 Ch0 保活与 NTP ClockSync");

    tokio::time::sleep(Duration::from_millis(60)).await;
    let link_snap = shm_reader.read_link_telemetry();
    assert_eq!(link_snap.session_gen, 0);
    assert!(link_snap.ntp_offset_ns != 0);
    assert!(link_snap.display_period_ns > 0);

    // 核查无 D-Bus 托盘宿主时 KsniTrayBackend 降级构造不报错退出
    let degraded = KsniTrayBackend::degraded(tray_idle);
    assert!(!degraded.is_host_registered());

    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_launch_single_gui_on_wireless_confirm_delivers_remaining_countdown_and_zero_zombies()
{
    let tmp = tempfile::tempdir().unwrap();
    let pid_file = tmp.path().join("mock_gui.pid");
    let script_path = tmp.path().join("mock_gui.sh");
    let script = format!(
        "#!/bin/sh\necho $$ > {}\nsleep 0.35\nexit 0\n",
        pid_file.display()
    );
    std::fs::write(&script_path, script).unwrap();
    std::fs::set_permissions(&script_path, PermissionsExt::from_mode(0o755)).unwrap();

    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: true,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg.wireless_confirm_timeout = Duration::from_secs(30);
    cfg.gui_launch_spec = GuiLaunchSpec {
        program: script_path,
        args: Vec::new(),
        env: Vec::new(),
    };

    let agent = start_agent_runtime(cfg).await.unwrap();

    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_autolaunch", 2).await;
    let _ = hmd.apply_permission("9999999999999999").await;
    hmd.send_connect_request().await;

    let mut state_rx = agent.state_rx.clone();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches!(
                state_rx.borrow_and_update().connection_state,
                ConnectionStateView::AwaitingWirelessConfirm(_)
            ) {
                break;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    // 期间再次点击托盘「打开控制面板」绝不重复拉起第二实例
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerTrayAction(
            pico_agent::tray::TrayAction::OpenGui,
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(180)).await;

    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QueryGuiSupervisorStats(tx))
        .await
        .unwrap();
    let (launch_count, _reaped, running) = rx.await.unwrap();
    assert_eq!(launch_count, 1, "同一时刻只允许单实例拉起 GUI");
    assert!(running);

    // 模拟 GUI 在倒计时中途连入 gui.sock -> 首包 HandshakeAck 准确下发当前剩余倒计时
    let (_gui_stream, ack) =
        connect_gui_client(&agent.runtime_paths.gui_socket(), DiagnosticLogLevel::Warn).await;
    match ack.initial_state.connection_state {
        ConnectionStateView::AwaitingWirelessConfirm(pending) => {
            assert!(
                pending.remaining_ms > 20_000 && pending.remaining_ms < 29_950,
                "HandshakeAck 应携带准确的实时剩余倒计时，实际 {}ms",
                pending.remaining_ms
            );
            assert_eq!(pending.hmd_name, "PICO Space Pro");
        }
        other => panic!("期望 HandshakeAck 内嵌 AwaitingWirelessConfirm, 实际: {other:?}"),
    }

    let child_pid: i32 = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (tx, rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryGuiSupervisorStats(tx))
                .await
                .unwrap();
            let (launched, reaped, still_running) = rx.await.unwrap();
            if launched == 1 && reaped == 1 && !still_running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("GuiSupervisor 应异步回收已退出的 GUI 子进程");

    let proc_stat = format!("/proc/{child_pid}/stat");
    if let Ok(stat_text) = std::fs::read_to_string(&proc_stat) {
        assert!(
            !stat_text.contains(") Z "),
            "检测到未回收僵尸进程: {stat_text}"
        );
    }

    agent.shutdown().await;
}
