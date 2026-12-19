use std::fs;
use std::os::unix::io::AsFd;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use pico_agent::gui_ipc::write_control_frame;
use pico_agent::runtime::RuntimeControlCommand;
use pico_ipc::control::{
    AudioOutputMode, ChromaHistoryColor, ColorMode, ConnectionStateView, ControlClientMessage,
    ControlCommand, FaceTrackingPreset, OpenXrRuntimeChoice, StreamingSettings, VstChromaKey,
};
use pico_ipc::shm::{MotionPoseState, PoseFrameData, Posef, Quatf, TrackingShmReader, Vec3f};
use pico_ipc::time::MonotonicNs;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ApplyConnectPermissionRequest, ChangeConfigEvent, ConnectionType,
    DeviceInfo, PicoConnectState,
};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::oneshot;

use crate::harness::*;

pub(crate) async fn run_preempt_and_config_phases(
    agent: &pico_agent::runtime::AgentRuntimeHandle,
    hmd1: &mut SimulatedHeadset,
    ctrl_stream: &mut UnixStream,
    vdisp_tracker: &Arc<ProbeVirtualDisplayTracker>,
    gen1: u64,
    dummy_pcm: &[u8],
    cfg_file_path: &Path,
) -> (SimulatedHeadset, SimulatedHeadset) {
    // -------------------------------------------------------------------------
    // 4) 新连接抢占 RAII 自动清理（活跃虚拟屏 + PICOTRK2 按世代清零 + 媒体门禁切换 + 定时器取消）
    // -------------------------------------------------------------------------
    hmd1.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "vdisp-req-1".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    let _ = hmd1.recv_next_ch1().await; // AddVirtualDisplayResponse
    let _ = hmd1.recv_next_ch1().await; // UpdateDisplay(add=true)
    assert_eq!(vdisp_tracker.created.lock().unwrap().len(), 1);

    // 写入有效位姿到 PICOTRK2 并确认只读映射可读到
    let ro_fd = agent.shm_writer.export_readonly_fd().unwrap();
    let shm_reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();
    agent.shm_writer.publish_pose(
        gen1,
        &PoseFrameData {
            sample_time: MonotonicNs::now(),
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: Quatf {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    },
                    position: Vec3f {
                        x: 0.3,
                        y: 1.6,
                        z: -0.2,
                    },
                },
                flags: 0x0F,
                ..MotionPoseState::default()
            },
            ..PoseFrameData::default()
        },
    );
    assert!(shm_reader.read_latest_pose().is_some());

    // L1：活跃 AuthorizedSession 期间，空 TCP 扫描、HTTP 垃圾探测与陌生设备 Ch0+Ch1 查询均绝不能踢掉当前会话！
    {
        let _idle_scanner = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
        let mut garbage_scanner = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
        let _ = garbage_scanner
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;

        let mut stranger = SimulatedHeadset::connect(agent.main_tcp_addr).await;
        stranger.complete_ch0_handshake("stranger_hmd_999", 2).await;
        stranger
            .send_ch1(&Ch1EventEnvelope::PreAuth(
                PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
                    device_info: Some(DeviceInfo {
                        device_id: "stranger_dev_999".to_owned(),
                        device_name: "Stranger".to_owned(),
                        device_os_type: "Android".to_owned(),
                        device_version: "6.3.1".to_owned(),
                    }),
                    connection_type: ConnectionType::Tcp.as_i32(),
                    token: String::new(),
                }),
            ))
            .await;
        match stranger.recv_next_ch1().await {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(resp)) => {
                assert_eq!(resp.result.unwrap().result_code, 0);
                assert_eq!(
                    resp.state_type,
                    PicoConnectState::Connected.as_i32(),
                    "陌生设备在活跃会话期间查询必须收到 Connected 状态而非踢掉原会话"
                );
            }
            other => panic!(
                "期望陌生设备收到 ApplyConnectPermissionResponse(Connected)，实际: {other:?}"
            ),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(vdisp_tracker.torndown.lock().unwrap().len(), 0);
        assert!(shm_reader.read_latest_pose().is_some());
        assert_eq!(agent.media_gate.current_authorized_gen(), gen1);
    }

    // 同设备合法重连完成 Ch0 握手 + Ch1 鉴权 -> 验证虚拟屏自动 RAII 清理、PICOTRK2 按世代清零、旧 gen1 音频被立即拦截
    let mut hmd2 = SimulatedHeadset::connect(agent.main_tcp_addr).await;
    hmd2.complete_ch0_handshake("joint_hmd_svc_1", 2).await;
    hmd2.apply_permission_and_connect().await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if vdisp_tracker.torndown.lock().unwrap().len() == 1
                && shm_reader.read_latest_pose().is_none()
                && agent.media_gate.current_authorized_gen() == 0
                && matches!(
                    agent.state_rx.borrow().connection_state,
                    ConnectionStateView::AwaitingWirelessConfirm(_)
                )
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("同设备通过 Ch1 鉴权重连必须自动清理虚拟屏、按世代清零 PICOTRK2、撤销旧媒体门禁并进入待确认态");

    let (stale_tx, stale_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: dummy_pcm.to_vec(),
            reply: stale_tx,
        })
        .await
        .unwrap();
    assert_eq!(stale_rx.await.unwrap(), 0);

    // 验证 AwaitingWirelessConfirm 下，同设备（joint_hmd_svc_1）通过 Ch1 鉴权重连可以取消挂起的 30 秒确认定时器并刷新确认令牌
    let mut hmd3 = SimulatedHeadset::connect(agent.main_tcp_addr).await;
    hmd3.complete_ch0_handshake("joint_hmd_svc_1", 2).await;
    hmd3.apply_permission_and_connect().await;
    let tok3 = tokio::time::timeout(Duration::from_secs(2), async {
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
        ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 103,
            command: ControlCommand::RespondWirelessConfirm {
                request_token: tok3,
                accept: true,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(ctrl_stream, 103).await;
    let _ = hmd3.recv_next_ch1().await; // ConnectResponse(Success)
    let _ = hmd3.recv_next_ch1().await; // UpdateGameEnvState
    let gen3 = agent.media_gate.current_authorized_gen();
    assert!(gen3 > gen1);

    // -------------------------------------------------------------------------
    // 5) 19 组 ChangeConfigEvent 双向同步、无损三字段与 connect.* 信任边界
    // -------------------------------------------------------------------------
    let updated_settings = StreamingSettings {
        desktop_sharpen_pct: 65,
        desktop_mipmap_bias: -0.75,
        desktop_clipboard: true,
        game_performance_panel: true,
        game_asw: true,
        game_sharpen_pct: 45,
        game_super_resolution: true,
        game_color_mode: ColorMode::Rec2020,
        game_gamma_ui: 1.12,
        developer_mode: false,
        alpha_enabled: true,
        depth_enabled: true,
        vst_chroma_key: Some(VstChromaKey {
            enabled: true,
            algorithm: 3,
            key_color: [0.0, 1.0, 0.0],
            similarity: 0.35,
            smoothness: 0.15,
            spill: 0.2,
            saturation_guard: 0.25,
            sv_weight: 0.5,
            transparency: 0.9,
            history_colors: vec![ChromaHistoryColor {
                key_color: [0.0, 1.0, 0.0],
                transparency: 0.9,
            }],
        }),
        game_hand_tracking: true,
        game_controller_sensitivity_pct: 70,
        game_face_tracking: FaceTrackingPreset::VrcftCompat,
        game_auto_bitrate: false,
        audio_desktop_spatial_enabled: false,
        audio_mic_enabled: false,
        audio_output: AudioOutputMode::Hmd,
        ..StreamingSettings::default()
    };

    write_control_frame(
        ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 104,
            command: ControlCommand::UpdateStreamingSettings(updated_settings.clone()),
        },
    )
    .await
    .unwrap();
    wait_control_response(ctrl_stream, 104).await;

    write_control_frame(
        ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 1045,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: true,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(ctrl_stream, 1045).await;

    // 收集头显收到的增量 ChangeConfigEvent，确认含 alpha/depth 与其他配置，且本地无损保留三字段
    let mut peer_cfg_jsons = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match tokio::time::timeout(Duration::from_millis(250), hmd3.recv_next_ch1()).await {
                Ok(Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ev))) => {
                    peer_cfg_jsons.push(ev.config_json_string);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    })
    .await
    .unwrap();
    assert!(
        peer_cfg_jsons.len() >= 10,
        "19 组全量修改应下发多条 ChangeConfigEvent，实际={}",
        peer_cfg_jsons.len()
    );
    let current_snap = agent.state_rx.borrow().clone();
    assert!(!current_snap.streaming_settings.developer_mode);
    assert!(current_snap.streaming_settings.alpha_enabled);
    assert!(current_snap.streaming_settings.depth_enabled);
    assert_eq!(current_snap.streaming_settings.game_sharpen_pct, 45);
    assert!(current_snap.openxr_runtime.is_pico_active);
    assert_eq!(
        current_snap.openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::OpenXr)
    );

    // 模拟头显发回夹带 connect.* 的 ChangeConfigEvent：串流字段同步，HostConnectPolicy 物理零改动
    let policy_before = current_snap.connect_policy.clone();
    let hostile_peer_cfg = serde_json::json!({
        "game": { "sharpenRate": 0.55 },
        "connect": {
            "verificationMode": "same_account",
            "confirmWirelessConnect": false,
            "autoConnect": true,
            "autoKmReverseControl": true,
            "accountUserId": "malicious_peer_uid"
        }
    })
    .to_string();
    hmd3.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: hostile_peer_cfg,
        },
    )))
    .await;

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let s = agent.state_rx.borrow().clone();
            if s.streaming_settings.game_sharpen_pct == 55 {
                assert_eq!(
                    s.connect_policy, policy_before,
                    "头显 ChangeConfigEvent 中的 connect.* 绝不能修改 HostConnectPolicy"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("头显合法串流参数变更应同步到快照且 HostConnectPolicy 零改动");

    let (sec_tx, sec_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QuerySecurityStats(sec_tx))
        .await
        .unwrap();
    assert!(sec_rx.await.unwrap().ignored_peer_connect_fields >= 4);

    // 验证在线 Authorized 会话中通过 SetSystemOpenXrRuntime 回滚与再激活时，
    // DaemonStateView.openxr_runtime.preferred_runtime 与落盘配置文件严格一致，且不向头显发送 game.runtime ChangeConfigEvent
    write_control_frame(
        ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 105,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: false,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(ctrl_stream, 105).await;
    assert!(!agent.state_rx.borrow().openxr_runtime.is_pico_active);
    assert_eq!(
        agent.state_rx.borrow().openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    let persisted_after_rollback: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(cfg_file_path).unwrap()).unwrap();
    assert_eq!(
        persisted_after_rollback["openxr_preferred_runtime"].as_str(),
        Some("steamxr")
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(120), async {
            loop {
                if let Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ev)) =
                    hmd3.recv_next_ch1().await
                    && ev.config_json_string.contains("\"runtime\"")
                {
                    return ev.config_json_string;
                }
            }
        })
        .await
        .is_err(),
        "SetSystemOpenXrRuntime 回滚不应向在线头显发送 game.runtime ChangeConfigEvent"
    );

    write_control_frame(
        ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 106,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: true,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(ctrl_stream, 106).await;
    assert!(agent.state_rx.borrow().openxr_runtime.is_pico_active);
    assert_eq!(
        agent.state_rx.borrow().openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::OpenXr)
    );
    let persisted_after_activate: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(cfg_file_path).unwrap()).unwrap();
    assert_eq!(
        persisted_after_activate["openxr_preferred_runtime"].as_str(),
        Some("openxr")
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(120), async {
            loop {
                if let Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ev)) =
                    hmd3.recv_next_ch1().await
                    && ev.config_json_string.contains("\"runtime\"")
                {
                    return ev.config_json_string;
                }
            }
        })
        .await
        .is_err(),
        "SetSystemOpenXrRuntime 激活不应向在线头显发送 game.runtime ChangeConfigEvent"
    );

    (hmd2, hmd3)
}
