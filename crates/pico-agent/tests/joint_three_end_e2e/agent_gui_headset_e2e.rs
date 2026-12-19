use std::fs;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pico_agent::audio::AUDIO_PCM_10MS_BYTES;
use pico_agent::channel_table::{ChannelTable, MediaChannelRole};
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::gui_ipc::write_control_frame;
use pico_agent::openxr_runtime::OpenXrRuntimeSwitcher;
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};
use pico_agent::tray::TrayMenuSnapshot;
use pico_ipc::control::{
    ConnectionStateView, ControlClientMessage, ControlCommand, DiagnosticLogLevel, VerificationMode,
};
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, RuntimePaths};
use pico_ipc::time::MonotonicNs;
use pico_protocol::ch0::{
    CMD_CLOCK_SYNC, CMD_KEEP_ALIVE, Ch0Packet, SWITCH_NAME_PDC, SWITCH_NAME_PICO_CONNECT,
    build_clock_sync_response, build_keep_alive_response,
};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event};
use pico_protocol::config::HostConnectPolicy;
use pico_protocol::frame::{CHANNEL_CH0, encode_mux_frame_bytes};
use pico_protocol::messages::{
    ClockSyncRequest, KeepAliveMessage, PchActiveEvent, PicoConnectState,
};
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;

use crate::agent_gui_flood_and_disconnect::{
    FloodAndDisconnectPaths, run_flood_disconnect_and_teardown,
};
use crate::agent_gui_preempt_and_config::run_preempt_and_config_phases;
use crate::harness::*;

// =============================================================================
// 联合场景 1：真实 pico-agent ↔ 真实 pico-gui 二进制 + 模拟头显全流程闭环
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joint_real_agent_real_gui_binary_headset_gate_confirm_reject_preempt_19cfg_and_flood() {
    let _serial = joint_lock().lock().await;

    let gui_bin = locate_or_build_pico_gui_bin();
    let cdylib_path = locate_or_build_cdylib();

    let tmp = tempfile::tempdir().unwrap();
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("pico-rs"));
    let active_rt_path = tmp.path().join("openxr/1/active_runtime.json");
    let pico_manifest_path = tmp.path().join("pico-rs/openxr_pico_manifest.json");
    fs::create_dir_all(active_rt_path.parent().unwrap()).unwrap();
    let original_active_json =
        br#"{"file_format_version":"1.0.0","runtime":{"library_path":"/opt/original_oxr.so"}}"#;
    fs::write(&active_rt_path, original_active_json).unwrap();

    let virtual_mic_writes = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let vdisp_tracker = Arc::new(ProbeVirtualDisplayTracker::default());
    let tray_snapshots = Arc::new(Mutex::new(Vec::<TrayMenuSnapshot>::new()));

    let cfg_file_path = tmp.path().join("agent_config.json");
    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.config_file_path = Some(cfg_file_path.clone());
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.advertise_ipv4_override = Some(Ipv4Addr::new(192, 168, 50, 16));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.ch0_keepalive_interval = Duration::from_millis(80);
    cfg.wireless_confirm_timeout = Duration::from_secs(30);
    cfg.shm_name = format!("pico-joint-s1-{}", std::process::id());
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: true,
        auto_connect: false,
        auto_km_reverse_control: false,
    });

    // 验证 GuiLaunchSpec::for_runtime_paths 默认透传 PICO_RS_RUNTIME_DIR，并将其程序路径指向真实编译出的 pico-gui 二进制
    assert!(
        cfg.gui_launch_spec
            .env
            .iter()
            .any(|(k, v)| { k == ENV_RUNTIME_DIR && Path::new(v) == runtime_paths.base_dir() })
    );
    let mut launch_spec = GuiLaunchSpec::for_runtime_paths(&runtime_paths);
    launch_spec.program = gui_bin.clone();
    launch_spec
        .env
        .push(("PICO_GUI_SMOKE_EXIT_MS".to_owned(), "1200".to_owned()));
    cfg.gui_launch_spec = launch_spec;

    cfg.openxr_switcher = Some(OpenXrRuntimeSwitcher::new(
        active_rt_path.clone(),
        pico_manifest_path.clone(),
        cdylib_path.clone(),
    ));
    cfg.audio_backend = Some(Box::new(ProbeAudioBackend {
        virtual_mic_writes: Arc::clone(&virtual_mic_writes),
        stop_count: Arc::new(Mutex::new(0)),
    }));
    cfg.tray_backend = Some(Box::new(ProbeTrayBackend {
        snapshots: Arc::clone(&tray_snapshots),
    }));
    cfg.virtual_display_cleanup = Some(vdisp_tracker.clone());
    cfg.virtual_display_provider = Some(Arc::new(
        crate::in_memory_vdisp::InMemoryVirtualOutputProvider::new(),
    ));

    let agent = start_agent_runtime(cfg).await.unwrap();

    // -------------------------------------------------------------------------
    // 1) 三级门禁：Ch0 完成前丢弃非 Ch0/PRC1 帧；PDC 保留不与音频/追踪冲突；未授权拦截 Ch1 与双向音频
    // -------------------------------------------------------------------------
    let mut ch_tbl = ChannelTable::new_tcp_initial();
    assert!(ChannelTable::is_reserved_service_name(SWITCH_NAME_PDC));
    ch_tbl
        .register_named_switch_channel(SWITCH_NAME_PICO_CONNECT, 1)
        .unwrap();
    ch_tbl
        .register_named_switch_channel(SWITCH_NAME_PDC, 7)
        .unwrap();
    let mic_ch = ch_tbl
        .allocate_authorized_media_channel(MediaChannelRole::HeadsetMicInbound)
        .unwrap();
    let trk_ch = ch_tbl
        .allocate_authorized_media_channel(MediaChannelRole::TrackingStream)
        .unwrap();
    assert_ne!(mic_ch, 7);
    assert_ne!(trk_ch, 7);
    assert_ne!(mic_ch, 2);
    assert_ne!(trk_ch, 2);
    assert_ne!(mic_ch, trk_ch);

    // L1：Ch0 握手完成前发送非 Ch0/PRC1 帧必须在独立握手预检阶段直接拒绝并关闭连接，绝不污染主状态机
    {
        let mut illegal_probe = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
        let pre_ch1 = encode_mux_frame_bytes(1, b"illegal-before-ch0").unwrap();
        let pre_ch9 = encode_mux_frame_bytes(9, b"illegal-ch9").unwrap();
        illegal_probe.write_all(&pre_ch1).await.unwrap();
        let _ = illegal_probe.write_all(&pre_ch9).await;
        let mut eof_buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(2), illegal_probe.read(&mut eof_buf))
            .await
            .expect("非法预检连接必须被及时关闭")
            .unwrap_or(0);
        assert_eq!(n, 0, "Ch0 完成前发非 Ch0/PRC1 帧必须直接断开拒绝");
    }

    let mut hmd1 = SimulatedHeadset::connect(agent.main_tcp_addr).await;
    hmd1.complete_ch0_handshake("joint_hmd_svc_1", 2).await;

    // 未授权态（Ch1Idle）发送 Ch1 业务事件与下行/上行音频必须 100% 拦截
    hmd1.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
        PchActiveEvent {
            active: true,
            show_cursor: true,
        },
    )))
    .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let (tx, rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QuerySecurityStats(tx))
                .await
                .unwrap();
            if rx.await.unwrap().blocked_unauth_ch1_events >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("未授权 Ch1 业务事件必须被拦截");

    let dummy_pcm = vec![0x33u8; AUDIO_PCM_10MS_BYTES];
    let (dl_tx, dl_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: dummy_pcm.clone(),
            reply: dl_tx,
        })
        .await
        .unwrap();
    assert_eq!(dl_rx.await.unwrap(), 0);
    hmd1.send_raw(&encode_mux_frame_bytes(3, &dummy_pcm).unwrap())
        .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(virtual_mic_writes.lock().unwrap().is_empty());

    // -------------------------------------------------------------------------
    // 2) 后台无在线 GUI 时自动拉起真实 pico-gui 二进制 + gui.lock 防双开 + 倒计时首包 + 异步回收零僵尸
    // -------------------------------------------------------------------------
    hmd1.apply_permission_and_connect().await;

    // 等待进入 AwaitingWirelessConfirm 且真实 pico-gui 子进程已由 GuiSupervisor 拉起并连入 gui.sock
    let gui_child_pid = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let is_waiting = matches!(
                agent.state_rx.borrow().connection_state,
                ConnectionStateView::AwaitingWirelessConfirm(_)
            );
            let (st_tx, st_rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryGuiSupervisorStats(st_tx))
                .await
                .unwrap();
            let (launches, _reaped, running) = st_rx.await.unwrap();

            let (cnt_tx, cnt_rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryActiveGuiClients(cnt_tx))
                .await
                .unwrap();
            let active_clients = cnt_rx.await.unwrap();

            let (pid_tx, pid_rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryGuiChildPid(pid_tx))
                .await
                .unwrap();
            let child_pid = pid_rx.await.unwrap();

            if is_waiting
                && launches == 1
                && running
                && active_clients >= 1
                && let Some(pid) = child_pid
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("真实 pico-gui 二进制必须由 GuiSupervisor 自动拉起并连入 gui.sock 完成握手");

    // 验证当首个真实 pico-gui 持有 gui.lock 时，第二个真实 pico-gui 实例立即以退出码 2 拒绝双开
    let second_gui_status = Command::new(&gui_bin)
        .env(ENV_RUNTIME_DIR, runtime_paths.base_dir())
        .status()
        .expect("启动第二个 pico-gui 测试单实例锁失败");
    assert_eq!(
        second_gui_status.code(),
        Some(2),
        "第二个 pico-gui 实例必须因 gui.lock 返回退出码 2 (EXIT_CODE_ALREADY_RUNNING)"
    );

    // 验证新连入 gui.sock 客户端首包 HandshakeAck 即带 AwaitingWirelessConfirm 剩余倒计时
    let (mut ctrl_stream, ack) =
        connect_control_client(&runtime_paths.gui_socket(), DiagnosticLogLevel::Warn).await;
    let confirm_token = match &ack.initial_state.connection_state {
        ConnectionStateView::AwaitingWirelessConfirm(p) => {
            assert!(
                p.remaining_ms > 0 && p.remaining_ms <= 30_000,
                "首包倒计时应处于 (0, 30000]ms，实际={}",
                p.remaining_ms
            );
            p.request_token
        }
        other => panic!("期望首包为 AwaitingWirelessConfirm，实际为 {other:?}"),
    };

    // 待确认期继续拦截下行音频采集与入站音频通道
    let (dl2_tx, dl2_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: dummy_pcm.clone(),
            reply: dl2_tx,
        })
        .await
        .unwrap();
    assert_eq!(dl2_rx.await.unwrap(), 0);
    assert!(virtual_mic_writes.lock().unwrap().is_empty());

    // 等待首个真实 pico-gui 在 PICO_GUI_SMOKE_EXIT_MS 到期后发送 Detach 正常退出，并被 GuiSupervisor 异步回收且零僵尸
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (st_tx, st_rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryGuiSupervisorStats(st_tx))
                .await
                .unwrap();
            let (launches, reaped, running) = st_rx.await.unwrap();
            if launches == 1 && reaped == 1 && !running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("真实 pico-gui 退出后 GuiSupervisor 必须异步回收退出码");
    assert!(
        !is_pid_zombie(gui_child_pid),
        "pico-gui 子进程 pid={gui_child_pid} 不应残留为 <defunct> 僵尸进程"
    );

    // -------------------------------------------------------------------------
    // 3) 30 秒确认期内主动拒绝双帧 -> Ch1Idle；重新发起并同意 -> Authorized + Ch0 保活与四时间戳 NTP
    // -------------------------------------------------------------------------
    write_control_frame(
        &mut ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 101,
            command: ControlCommand::RespondWirelessConfirm {
                request_token: confirm_token,
                accept: false,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut ctrl_stream, 101).await;

    // 核验头显准确收到拒绝双帧：① ConnectToExternalDeviceResponse(Failed, Idle) + ② UpdateDeviceStateEvent(Idle)
    match hmd1.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(r)) => {
            assert_ne!(r.result.unwrap().result_code, 0);
            assert_eq!(r.state_type, PicoConnectState::Idle.as_i32());
        }
        other => {
            panic!("拒绝首帧期望 ConnectToExternalDeviceResponse(Failed, Idle)，实际: {other:?}")
        }
    }
    match hmd1.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(ev)) => {
            assert_eq!(ev.state_type, PicoConnectState::Idle.as_i32());
        }
        other => panic!("拒绝第二帧期望 UpdateDeviceStateEvent(Idle)，实际: {other:?}"),
    }
    assert!(matches!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::Ch1Idle
    ));
    assert!(!agent.state_rx.borrow().disconnect_enabled);

    // 再次发起连接并同意 -> Authorized
    hmd1.apply_permission_and_connect().await;
    let accept_token = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let ConnectionStateView::AwaitingWirelessConfirm(p) =
                &agent.state_rx.borrow().connection_state
            {
                return p.request_token;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    write_control_frame(
        &mut ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 102,
            command: ControlCommand::RespondWirelessConfirm {
                request_token: accept_token,
                accept: true,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut ctrl_stream, 102).await;

    match hmd1.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(r)) => {
            assert_eq!(r.result.unwrap().result_code, 0);
            assert_eq!(r.state_type, PicoConnectState::Connected.as_i32());
        }
        other => panic!("同意连接首帧期望 ConnectResponse(Success, Connected)，实际: {other:?}"),
    }
    match hmd1.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(ev)) => {
            let caps = &agent.state_rx.borrow().host_capabilities.video_and_memory;
            let expected_code = if !caps.supported_codecs.is_empty() {
                0
            } else {
                -1
            };
            assert_eq!(ev.result.unwrap().result_code, expected_code);
        }
        other => panic!("同意连接第二帧期望 UpdateGameEnvState，实际: {other:?}"),
    }

    // 响应一轮 Ch0 KeepAlive + 四时间戳 ClockSync NTP，验证写入 PICOTRK2 RTT
    let mut answered_ka = false;
    let mut answered_cs = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !(answered_ka && answered_cs) {
            let f = hmd1.recv_frame().await;
            if f.channel != CHANNEL_CH0 {
                continue;
            }
            if let Ok(Ch0Packet::Request { cmd, seq, payload }) = Ch0Packet::decode(&f.payload) {
                if cmd == CMD_KEEP_ALIVE && !answered_ka {
                    let req = KeepAliveMessage::decode(payload.as_ref()).unwrap();
                    hmd1.send_ch0(&build_keep_alive_response(seq, &req)).await;
                    answered_ka = true;
                } else if cmd == CMD_CLOCK_SYNC && !answered_cs {
                    let req = ClockSyncRequest::decode(payload.as_ref()).unwrap();
                    let t2 = MonotonicNs::now_non_negative_us();
                    let t3 = MonotonicNs::now_non_negative_us();
                    let resp = pico_protocol::messages::ClockSyncResponse {
                        seq: req.seq,
                        client_send_us: req.client_send_us,
                        server_recv_us: t2,
                        server_send_us: t3,
                    };
                    hmd1.send_ch0(&build_clock_sync_response(seq, &resp)).await;
                    answered_cs = true;
                }
            }
        }
    })
    .await
    .expect("Authorized 后必须持续完成 Ch0 KeepAlive 与四时间戳 NTP 时钟同步");

    let gen1 = agent.media_gate.current_authorized_gen();
    assert!(gen1 > 0);
    let (dl_ok_tx, dl_ok_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: dummy_pcm.clone(),
            reply: dl_ok_tx,
        })
        .await
        .unwrap();
    assert_eq!(dl_ok_rx.await.unwrap(), 0);

    let (hmd2, mut hmd3) = run_preempt_and_config_phases(
        &agent,
        &mut hmd1,
        &mut ctrl_stream,
        &vdisp_tracker,
        gen1,
        &dummy_pcm,
        &cfg_file_path,
    )
    .await;

    run_flood_disconnect_and_teardown(
        &agent,
        ctrl_stream,
        &mut hmd3,
        FloodAndDisconnectPaths {
            runtime_paths: &runtime_paths,
            cfg_file_path: &cfg_file_path,
            active_rt_path: &active_rt_path,
            pico_manifest_path: &pico_manifest_path,
            cdylib_path: &cdylib_path,
            original_active_json,
        },
    )
    .await;

    drop(hmd1);
    drop(hmd2);
    drop(hmd3);
    agent.shutdown().await;
}
