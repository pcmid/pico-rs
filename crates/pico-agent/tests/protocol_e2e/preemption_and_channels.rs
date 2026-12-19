use std::os::unix::io::AsFd;
use std::sync::Arc;
use std::time::Duration;

use crate::harness::*;
use crate::in_memory_vdisp;
use pico_agent::connection_slot::VirtualDisplayCleanup;
use pico_agent::daemon_core::HostConfigStore;
use pico_agent::gui_ipc::write_control_frame;
use pico_agent::runtime::{RuntimeControlCommand, start_agent_runtime};
use pico_ipc::control::{
    AudioOutputMode, ChromaHistoryColor, ColorMode, ConnectionStateView, ControlClientMessage,
    ControlCommand, DiagnosticLogLevel, FaceTrackingPreset, OpenXrRuntimeChoice, StreamingSettings,
    VerificationMode, VstChromaKey,
};
use pico_ipc::shm::{PoseFrameData, TrackingShmReader};
use pico_ipc::time::MonotonicNs;
use pico_protocol::ch0::{SWITCH_NAME_PDC, SWITCH_NAME_PICO_CONNECT};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event};
use pico_protocol::config::{HostConnectPolicy, encode_full_wire_config_for_mode};
use pico_protocol::frame::{CHANNEL_PREAMBLE, Prc1Preamble};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ApplyConnectPermissionRequest, ChangeConfigEvent,
    CloseDisplayRequest, ConnectionType, DeviceInfo, DisplayResolution, DynamicCommandEvent,
    InputDeviceEvent, PchActiveEvent, PicoConnectState, SetDisplayResolutionRequest,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preemption_cleans_virtual_displays_shm_timers_and_19_group_config_sync_isolates_host_policy()
 {
    let tmp = tempfile::tempdir().unwrap();
    let vdisp_tracker = Arc::new(MockVirtualDisplayTracker::default());
    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::SameAccount,
        account_user_id: Some("owner_uid_2026".to_owned()),
        confirm_wireless_connect: true,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    let fake_pico_so = tmp.path().join("libopenxr_pico.so");
    std::fs::write(&fake_pico_so, b"ELF").unwrap();
    cfg.openxr_switcher = Some(pico_agent::openxr_runtime::OpenXrRuntimeSwitcher::new(
        tmp.path().join("openxr/1/active_runtime.json"),
        tmp.path().join("pico-rs/openxr_pico_manifest.json"),
        fake_pico_so,
    ));
    cfg.virtual_display_cleanup =
        Some(Arc::clone(&vdisp_tracker) as Arc<dyn VirtualDisplayCleanup>);
    cfg.virtual_display_provider = Some(Arc::new(
        in_memory_vdisp::InMemoryVirtualOutputProvider::new(),
    ));
    let pch_sink: Arc<
        std::sync::Mutex<Option<Arc<dyn pico_agent::host_input_capture::HostInputEventSink>>>,
    > = Arc::new(std::sync::Mutex::new(None));
    struct InMemoryEchoHostCapture {
        sink_slot: Arc<
            std::sync::Mutex<Option<Arc<dyn pico_agent::host_input_capture::HostInputEventSink>>>,
        >,
        kbd_forward: bool,
    }
    impl pico_agent::host_input_capture::CustomHostCaptureBackend for InMemoryEchoHostCapture {
        fn on_attach_sink(
            &mut self,
            sink: Arc<dyn pico_agent::host_input_capture::HostInputEventSink>,
        ) {
            *self.sink_slot.lock().unwrap() = Some(sink);
        }
        fn on_enter_pch(
            &mut self,
            keyboard_forward: bool,
            _sink: &dyn pico_agent::host_input_capture::HostInputEventSink,
        ) {
            self.kbd_forward = keyboard_forward;
        }
        fn on_set_keyboard_forward(
            &mut self,
            forward: bool,
            sink: &dyn pico_agent::host_input_capture::HostInputEventSink,
        ) {
            let was_on = self.kbd_forward;
            self.kbd_forward = forward;
            if was_on && !forward {
                sink.emit(
                    pico_agent::host_input_capture::HostInputCaptureEvent::KeyboardForwardStopped {
                        released_keys: Vec::new(),
                    },
                );
            }
        }
        fn on_exit_pch(
            &mut self,
            remote_initiated: bool,
            reason: pico_agent::host_input_capture::HostCaptureDeactivateReason,
            sink: &dyn pico_agent::host_input_capture::HostInputEventSink,
        ) {
            self.kbd_forward = false;
            sink.emit(
                pico_agent::host_input_capture::HostInputCaptureEvent::Deactivated {
                    reason,
                    released_buttons: Vec::new(),
                    released_keys: Vec::new(),
                    emit_keyboard_reset: false,
                    emit_pch_inactive: !remote_initiated,
                },
            );
        }
    }
    cfg.host_input_capture_backend = Some(Box::new(InMemoryEchoHostCapture {
        sink_slot: Arc::clone(&pch_sink),
        kbd_forward: false,
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();
    let ro_fd = agent.shm_writer.export_readonly_fd().unwrap();
    let shm_reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();

    // 1. 同账号校验：错误 Token 拒绝，正确 Token 免无线确认直连进入 Authorized
    let tcp_1 = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd_1 = MockHeadsetConn::new(tcp_1);
    hmd_1.complete_ch0_handshake("hmd_same_acc_1", 2).await;

    let bad_perm = hmd_1.apply_permission("wrong_uid").await;
    assert_ne!(bad_perm.result.unwrap().result_code, 0);

    let ok_perm = hmd_1.apply_permission("owner_uid_2026").await;
    assert_eq!(ok_perm.result.unwrap().result_code, 0);
    hmd_1.send_connect_request().await;
    let _ = hmd_1.recv_next_ch1().await;
    let _ = hmd_1.recv_next_ch1().await;

    let g1 = agent.media_gate.current_authorized_gen();
    assert_ne!(g1, 0);
    agent.shm_writer.publish_pose(
        g1,
        &PoseFrameData {
            sample_time: MonotonicNs::from_raw_ns(777_000),
            ..PoseFrameData::default()
        },
    );
    assert!(shm_reader.read_latest_pose().is_some());

    // 2. 虚拟屏创建 -> 切分辨率 -> PCH 非对称回显 -> kbd_forward 边沿键盘重置
    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "req_add_1".to_owned(),
                frame_rate: 90,
            }),
        ))
        .await;
    let added_id = match hmd_1.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            assert_eq!(r.result.unwrap().result_code, 0);
            r.display_info.unwrap().display_id
        }
        other => panic!("期望 AddVirtualDisplayResponse, 实际: {other:?}"),
    };
    match hmd_1.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(u)) => {
            assert!(u.add_flag);
            assert_eq!(u.display_info.unwrap().display_id, added_id);
        }
        other => panic!("期望 UpdateDisplayEvent(add_flag=true), 实际: {other:?}"),
    }

    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
                request_id: "req_res_1".to_owned(),
                display_id: added_id.clone(),
                resolution: Some(DisplayResolution {
                    width: 3840.0,
                    height: 2160.0,
                    scale: 1.0,
                }),
            }),
        ))
        .await;
    assert!(matches!(
        hmd_1.recv_next_ch1().await,
        Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(_))
    ));
    assert!(matches!(
        hmd_1.recv_next_ch1().await,
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(_))
    ));

    // 方案 B（S09 f#19006 -> f#19008）：头显主动发来 PCHActiveEvent(active=true) 且 evdev 捕获可用时，
    // 立即原样回显 PCHActiveEvent(active=true) 进入态 B；kbd_forward on->off 发 4 字节 keyboard_reset；
    // 收到 PCHActiveEvent(active=false) 时释放捕获且不回显。
    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
            PchActiveEvent {
                active: true,
                show_cursor: false,
            },
        )))
        .await;
    match hmd_1.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(echo)) => assert!(echo.active),
        other => panic!(
            "头显主动发起 PCHActiveEvent(true) 必须立即回显 PCHActiveEvent(true), 实际: {other:?}"
        ),
    }
    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DynamicCommand(
            DynamicCommandEvent {
                command: "kbd_forward_on".to_owned(),
            },
        )))
        .await;
    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DynamicCommand(
            DynamicCommandEvent {
                command: "kbd_forward_off".to_owned(),
            },
        )))
        .await;
    match hmd_1.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)) => {
            assert_eq!(ev, InputDeviceEvent::keyboard_reset());
        }
        other => panic!("期望 kbd_forward on->off 触发 keyboard_reset, 实际: {other:?}"),
    }
    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
            PchActiveEvent {
                active: false,
                show_cursor: false,
            },
        )))
        .await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 3. 19 组 ChangeConfigEvent 双向同步 + PeerConfigPatch 物理不碰 HostConnectPolicy
    let (mut gui, _) =
        connect_gui_client(&agent.runtime_paths.gui_socket(), DiagnosticLogLevel::Warn).await;
    let updated_settings = StreamingSettings {
        desktop_sharpen_pct: 99,
        desktop_mipmap_bias: -0.05,
        desktop_clipboard: true,
        game_performance_panel: true,
        game_asw: true,
        game_sharpen_pct: 41,
        game_super_resolution: true,
        game_gamma_ui: 1.16,
        game_color_mode: ColorMode::Rec2020,
        developer_mode: false,
        alpha_enabled: true,
        depth_enabled: true,
        vst_chroma_key: Some(VstChromaKey {
            enabled: true,
            algorithm: 3,
            key_color: [0.0, 1.0, 0.0],
            similarity: 0.4,
            smoothness: 0.1,
            spill: 0.2,
            saturation_guard: 0.3,
            sv_weight: 0.5,
            transparency: 0.9,
            history_colors: vec![ChromaHistoryColor {
                key_color: [0.0, 1.0, 0.0],
                transparency: 1.0,
            }],
        }),
        game_hand_tracking: true,
        game_controller_sensitivity_pct: 74,
        game_face_tracking: FaceTrackingPreset::VrcftCompat,
        game_auto_bitrate: false,
        audio_desktop_spatial_enabled: false,
        audio_mic_enabled: false,
        audio_output: AudioOutputMode::Hmd,
        ..StreamingSettings::default()
    };

    write_control_frame(
        &mut gui,
        &ControlClientMessage::Request {
            request_id: 201,
            command: ControlCommand::UpdateStreamingSettings(updated_settings.clone()),
        },
    )
    .await
    .unwrap();

    let all_patches = StreamingSettings::default().diff_patches(&updated_settings);
    assert_eq!(all_patches.len(), 19);
    let mut received_wire_keys = Vec::new();
    for _ in 0..all_patches.len() {
        match hmd_1.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(c)) => {
                received_wire_keys.push(c.config_json_string);
            }
            other => panic!("期望 ChangeConfigEvent, 实际: {other:?}"),
        }
    }
    let joined = received_wire_keys.join("\n");
    assert!(joined.contains("\"sharpenRate\":0.95"));
    assert!(joined.contains("\"gamma\":1.044"));
    assert!(joined.contains("\"controllerSensitivity\":37"));
    assert!(joined.contains("\"faceTrackingTransferProtocol\":2"));
    assert!(!joined.contains("\"runtime\":"));
    assert!(!joined.contains("edgeSmoothing"));

    write_control_frame(
        &mut gui,
        &ControlClientMessage::Request {
            request_id: 2015,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: true,
            },
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if agent.state_rx.borrow().openxr_runtime.is_pico_active {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("SetSystemOpenXrRuntime(true) 应激活本机 PICO OpenXR");
    assert_eq!(
        agent.state_rx.borrow().openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::OpenXr)
    );

    // HMD 回发包含恶意 connect.* 注入的 ChangeConfigEvent -> HostConnectPolicy 绝不被改动
    let malicious = r#"{
        "connect": {
            "verification": false,
            "token": "attacker",
            "confirmWirelessConnect": false,
            "autoConnect": true,
            "autoKmReverseControl": true
        },
        "game": { "asw": false, "performancePanel": false }
    }"#;
    hmd_1
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
            ChangeConfigEvent {
                config_json_string: malicious.to_owned(),
            },
        )))
        .await;

    tokio::time::sleep(Duration::from_millis(80)).await;
    let snap = agent.state_rx.borrow().clone();
    assert!(!snap.streaming_settings.game_asw);
    assert!(snap.connect_policy.confirm_wireless_connect);
    assert!(!snap.connect_policy.auto_connect);
    assert!(!snap.connect_policy.auto_km_reverse_control);

    let reloaded = HostConfigStore::load_or_default(tmp.path().join("agent_config.json")).unwrap();
    assert!(!reloaded.streaming.developer_mode);
    assert!(reloaded.streaming.alpha_enabled);
    assert_eq!(
        reloaded.openxr_preferred_runtime(),
        Some(OpenXrRuntimeChoice::OpenXr)
    );
    assert_eq!(
        reloaded.connect_policy.account_user_id.as_deref(),
        Some("owner_uid_2026")
    );
    let wireless_json: serde_json::Value = serde_json::from_str(
        &encode_full_wire_config_for_mode(
            &reloaded.streaming,
            &reloaded.connect_policy,
            &[],
            false,
        )
        .unwrap(),
    )
    .unwrap();
    let dpvr_json: serde_json::Value = serde_json::from_str(
        &encode_full_wire_config_for_mode(&reloaded.streaming, &reloaded.connect_policy, &[], true)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(wireless_json["game"]["gamma"], 1.044);
    assert_eq!(dpvr_json["game"]["gamma"], 1.16);
    assert_eq!(wireless_json["game"]["alpha_extension"], false);

    // 4. 通过 GUI `ControlCommand::ConnectManualPeer` 主动反连新头显端点并抢占旧连接 -> 清理虚拟屏与 SHM
    let hmd2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hmd2_port = hmd2_listener.local_addr().unwrap().port();
    write_control_frame(
        &mut gui,
        &ControlClientMessage::Request {
            request_id: 202,
            command: ControlCommand::ConnectManualPeer {
                peer_ip: "127.0.0.1".to_owned(),
                peer_port: Some(hmd2_port),
            },
        },
    )
    .await
    .unwrap();

    let (tcp_2, _) = tokio::time::timeout(Duration::from_secs(3), hmd2_listener.accept())
        .await
        .expect("ConnectManualPeer 应主动反向拨号目标端点")
        .unwrap();
    let mut hmd_2 = MockHeadsetConn::new(tcp_2);
    let prc1_first = hmd_2.recv_frame().await;
    assert_eq!(prc1_first.channel, CHANNEL_PREAMBLE);
    let _ = Prc1Preamble::decode_from_mux(&prc1_first).unwrap();

    // 同步发送头显侧 17 字节 PRC1 帧确认识别计数
    let peer_prc1 = Prc1Preamble::new([0xAA, 0xBB, 0xCC, 0xDD, 1, 2, 3, 4]).encode_frame();
    hmd_2.send_bytes(&peer_prc1).await;

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if agent.media_gate.current_authorized_gen() == 0
                && !vdisp_tracker.torndown.lock().unwrap().is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("新连接抢占应自动清理旧虚拟屏与媒体门禁");

    assert!(vdisp_tracker.torndown.lock().unwrap().contains(&added_id));
    assert!(shm_reader.read_latest_pose().is_none());

    // 关闭旧连接 hmd_1 不应误杀新连接 hmd_2
    drop(hmd_1);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::HandshakingCh0
    );

    hmd_2.complete_ch0_handshake("hmd_preempt_2", 2).await;
    let _ = hmd_2.apply_permission("owner_uid_2026").await;
    hmd_2.send_connect_request().await;
    let _ = hmd_2.recv_next_ch1().await;
    let _ = hmd_2.recv_next_ch1().await;
    hmd_2
        .send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "r2".to_owned(),
                frame_rate: 90,
            }),
        ))
        .await;
    let v2_id = match hmd_2.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            r.display_info.unwrap().display_id
        }
        other => panic!("unexpected: {other:?}"),
    };
    let _ = hmd_2.recv_next_ch1().await;
    hmd_2
        .send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(
            CloseDisplayRequest {
                request_id: "c2".to_owned(),
                display_id: vec![v2_id.clone()],
            },
        )))
        .await;
    assert!(matches!(
        hmd_2.recv_next_ch1().await,
        Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayResponse(_))
    ));
    match hmd_2.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(u)) => {
            assert!(!u.add_flag);
            assert_eq!(u.display_info.unwrap().display_id, v2_id);
        }
        other => panic!("关闭虚拟屏后必须补发 UpdateDisplayEvent(add_flag=false), 实际: {other:?}"),
    }

    let (tx, rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QuerySecurityStats(tx))
        .await
        .unwrap();
    let stats = rx.await.unwrap();
    assert!(stats.prc1_reconnects >= 1);
    assert!(stats.ignored_peer_connect_fields >= 5);

    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wireless_confirm_timeout_emits_dual_reject_frames_and_preemption_cancels_timer() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: true,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg.wireless_confirm_timeout = Duration::from_millis(220);

    let agent = start_agent_runtime(cfg).await.unwrap();

    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_timeout", 2).await;
    let _ = hmd.apply_permission("0000").await;
    hmd.send_connect_request().await;

    let f1 = hmd.recv_next_ch1().await;
    let f2 = hmd.recv_next_ch1().await;
    assert!(matches!(
        f1,
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(ref r))
            if r.result.as_ref().unwrap().result_code == -1
    ));
    assert!(matches!(
        f2,
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(u)) if u.state_type == PicoConnectState::Idle.as_i32()
    ));
    assert_eq!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::Ch1Idle
    );

    hmd.send_connect_request().await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(matches!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::AwaitingWirelessConfirm(_)
    ));

    // L1：等待无线确认弹窗期间，另一台陌生头显连入只能拿到 state_type = Connecting，绝不打断原确认弹窗
    {
        let tcp_stranger = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
        let mut stranger = MockHeadsetConn::new(tcp_stranger);
        stranger
            .complete_ch0_handshake("hmd_stranger_conn", 2)
            .await;
        stranger
            .send_ch1(&Ch1EventEnvelope::PreAuth(
                PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
                    device_info: Some(DeviceInfo {
                        device_id: "hmd_stranger_dev_99".to_owned(),
                        device_name: "Stranger HMD".to_owned(),
                        device_os_type: "Android".to_owned(),
                        device_version: "6.3.1".to_owned(),
                    }),
                    connection_type: ConnectionType::Tcp.as_i32(),
                    token: "0000".to_owned(),
                }),
            ))
            .await;
        match stranger.recv_next_ch1().await {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(resp)) => {
                assert_eq!(resp.result.unwrap().result_code, 0);
                assert_eq!(
                    resp.state_type,
                    PicoConnectState::Connecting.as_i32(),
                    "AwaitingWirelessConfirm 期间陌生头显必须收到 Connecting 状态"
                );
            }
            other => panic!("期望 ApplyConnectPermissionResponse(Connecting)，实际: {other:?}"),
        }
        assert!(
            matches!(
                agent.state_rx.borrow().connection_state,
                ConnectionStateView::AwaitingWirelessConfirm(_)
            ),
            "陌生头显查询不得打断当前 AwaitingWirelessConfirm 弹窗"
        );
    }

    // 同一台头显（hmd_timeout）通过 Ch1 鉴权重连，才合法接管并取消挂起的 220ms 确认定时器
    let tcp2 = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd2 = MockHeadsetConn::new(tcp2);
    hmd2.complete_ch0_handshake("hmd_timeout", 2).await;
    let perm2 = hmd2.apply_permission("0000").await;
    assert_eq!(perm2.result.unwrap().result_code, 0);
    assert_eq!(perm2.state_type, PicoConnectState::Idle.as_i32());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::Ch1Idle
    );

    agent.shutdown().await;
}

#[test]
fn dynamic_channel_table_never_conflicts_with_pdc_on_arbitrary_channel() {
    use pico_agent::channel_table::{ChannelTable, MediaChannelRole};

    for pdc_ch in [2u8, 3u8, 4u8, 7u8] {
        let mut table = ChannelTable::new_tcp_initial();
        assert!(ChannelTable::is_reserved_service_name("PDC"));
        table
            .register_named_switch_channel(SWITCH_NAME_PICO_CONNECT, 1)
            .unwrap();
        table
            .register_named_switch_channel(SWITCH_NAME_PDC, pdc_ch)
            .unwrap();

        let mic_ch = table
            .allocate_authorized_media_channel(MediaChannelRole::HeadsetMicInbound)
            .unwrap();
        let trk_ch = table
            .allocate_authorized_media_channel(MediaChannelRole::TrackingStream)
            .unwrap();
        assert_ne!(mic_ch, pdc_ch);
        assert_ne!(trk_ch, pdc_ch);
        assert_ne!(mic_ch, trk_ch);
        assert_ne!(mic_ch, 1);
        assert_ne!(trk_ch, 1);
        assert!(
            table
                .bind_authorized_media_channel(pdc_ch, MediaChannelRole::VideoStream)
                .is_err()
        );
    }
}
