use std::sync::Arc;
use std::time::Duration;

use crate::harness::*;
use crate::in_memory_vdisp;
use pico_agent::gui_ipc::{read_control_frame, write_control_frame};
use pico_agent::runtime::{RuntimeControlCommand, start_agent_runtime};
use pico_ipc::control::{
    ControlClientMessage, ControlHandshake, ControlServerMessage, DiagnosticFrame,
    DiagnosticLogLevel, HostCapabilities, VideoAndMemoryCapabilities, VideoCodecCapability,
    VideoEncoderBackendKind,
};
use pico_ipc::shm::PoseFrameData;
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;
use pico_protocol::ch0::{
    CMD_CLOCK_SYNC, Ch0Packet, build_clock_sync_request, build_clock_sync_response,
};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event};
use pico_protocol::config::HostConnectPolicy;
use pico_protocol::frame::CHANNEL_CH0;
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ClockSyncRequest, CloseDisplayRequest, ConnectionType,
    DisconnectFromPeerDeviceRequest, DisplayResolution, DynamicCommandEvent,
};
use prost::Message;
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::oneshot;

// =============================================================================
// 5. 修复 1：Ch0 ClockSync 单调时钟域、相对首包基线漂移、断链重置与无位姿 0.0 Hz
// =============================================================================

#[test]
fn clock_sync_tracker_computes_monotonic_drift_and_resets_baseline_on_clear() {
    let mut tracker = pico_agent::protocol_session::ClockSyncTracker::new();
    assert!(!tracker.is_synced());
    assert_eq!(tracker.baseline_offset_ns(), None);
    assert_eq!(tracker.clock_drift_ns(), 0);

    // 模拟宿主机开机 100s（t1=100_000_000 us），头显开机 600s（领先 +500s），往返延迟 4ms
    let host_t1_1 = 100_000_000_u64;
    let hmd_t2_1 = 600_002_000_u64;
    let hmd_t3_1 = 600_002_100_u64;
    let host_t4_1 = 100_004_100_u64;
    tracker.record_outbound_with_seq_and_t1(1, host_t1_1);
    let m1 = tracker
        .complete_inbound_at_t4(1, host_t1_1, hmd_t2_1, hmd_t3_1, host_t4_1)
        .unwrap();
    assert!(tracker.is_synced());
    assert_eq!(m1.ntp_offset_ns, 500_000_000_000);
    assert_eq!(tracker.baseline_offset_ns(), Some(500_000_000_000));
    assert_eq!(m1.clock_drift_ns, 0);
    assert_eq!(tracker.clock_drift_ns(), 0);

    // 同一次连接第 2 包：头显单调时钟相对基线漂移 +1.25ms（+1_250 us）
    // EWMA 平滑更新（alpha=0.125）吸收单包抖动，仅步进 +156_250 ns；残余偏移为 +1_093_750 ns
    let host_t1_2 = 101_000_000_u64;
    let hmd_t2_2 = 601_003_250_u64;
    let hmd_t3_2 = 601_003_350_u64;
    let host_t4_2 = 101_004_100_u64;
    tracker.record_outbound_with_seq_and_t1(2, host_t1_2);
    let m2 = tracker
        .complete_inbound_at_t4(2, host_t1_2, hmd_t2_2, hmd_t3_2, host_t4_2)
        .unwrap();
    assert_eq!(m2.ntp_offset_ns, 500_001_250_000);
    assert_eq!(m2.clock_drift_ns, 156_250);
    assert_eq!(tracker.clock_drift_ns(), 156_250);
    assert_eq!(m2.residual_offset_ns, 1_093_750);

    // 连续多轮稳定保持 +1.25ms 漂移 -> EWMA 平滑收敛至 +1.25ms，残余偏移回到亚毫秒级
    for i in 3u32..=32 {
        let t1_i = 100_000_000_u64 + u64::from(i) * 1_000_000;
        let t2_i = t1_i + 500_003_250;
        let t3_i = t2_i + 100;
        let t4_i = t1_i + 4_100;
        tracker.record_outbound_with_seq_and_t1(i, t1_i);
        let _ = tracker
            .complete_inbound_at_t4(i, t1_i, t2_i, t3_i, t4_i)
            .unwrap();
    }
    assert!(
        (tracker.clock_drift_ns() - 1_250_000).abs() < 50_000,
        "持续稳定漂移后 clock_drift_ns 必须平滑收敛至 +1.25ms，实际 {}",
        tracker.clock_drift_ns()
    );
    assert!(
        tracker.residual_offset_ns().abs() < 50_000,
        "收敛后残余偏移必须趋近 0，实际 {}",
        tracker.residual_offset_ns()
    );

    // 重连或会话断开：基线与漂移重置为未同步，下一次同步重新建立新基线
    tracker.clear();
    assert!(!tracker.is_synced());
    assert_eq!(tracker.baseline_offset_ns(), None);
    assert_eq!(tracker.clock_drift_ns(), 0);

    tracker.record_outbound_with_seq_and_t1(3, 200_000_000);
    let m3 = tracker
        .complete_inbound_at_t4(3, 200_000_000, 210_002_000, 210_002_100, 200_004_100)
        .unwrap();
    assert!(tracker.is_synced());
    assert_eq!(m3.ntp_offset_ns, 10_000_000_000);
    assert_eq!(m3.clock_drift_ns, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clock_sync_monotonic_e2e_and_zero_hz_without_fresh_poses() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        confirm_wireless_connect: false,
        ..HostConnectPolicy::default()
    });
    cfg.ch0_keepalive_interval = Duration::from_millis(20);
    cfg.clock_sync_steady_interval = Duration::from_millis(20);

    let agent = start_agent_runtime(cfg).await.unwrap();
    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_test0001", 2).await;

    // 1) 头显主动向 pico-agent 发 Ch0 ClockSyncRequest，验证返回的 t2/t3 处于本机单调时钟微秒域（而非 1970 墙钟）
    let before_us = MonotonicNs::now_non_negative_us();
    hmd.send_ch0(&build_clock_sync_request(
        77,
        &ClockSyncRequest {
            seq: 77,
            client_send_us: before_us,
        },
    ))
    .await;
    let cs_resp = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let f = hmd.recv_frame().await;
            if f.channel != CHANNEL_CH0 {
                continue;
            }
            if let Ok(Ch0Packet::Response {
                seq: 77,
                error_code: 0,
                payload,
            }) = Ch0Packet::decode(&f.payload)
            {
                return pico_protocol::messages::ClockSyncResponse::decode(payload.as_ref())
                    .unwrap();
            }
        }
    })
    .await
    .expect("应收到 Ch0 ClockSyncResponse");
    let after_us = MonotonicNs::now_non_negative_us();
    assert!(
        cs_resp.server_recv_us >= before_us
            && cs_resp.server_recv_us <= after_us.saturating_add(50_000),
        "t2 必须在 CLOCK_MONOTONIC 微秒域内：before={before_us}, t2={}, after={after_us}",
        cs_resp.server_recv_us
    );
    assert!(cs_resp.server_send_us >= cs_resp.server_recv_us);

    // 2) 进入 Authorized 但不发布任何位姿帧 -> tracking_hz 必须为 0.0（绝不能假报 90.0 Hz）
    let perm = hmd.apply_permission("").await;
    assert_eq!(perm.result.unwrap().result_code, 0);
    hmd.send_connect_request().await;
    let _ = hmd.recv_next_ch1().await;
    let _ = hmd.recv_next_ch1().await;

    // 连入 gui.sock 观察 TrackingTelemetry
    let gui_stream = UnixStream::connect(agent.runtime_paths.gui_socket())
        .await
        .unwrap();
    let (mut gui_r, mut gui_w) = gui_stream.into_split();
    write_control_frame(
        &mut gui_w,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }),
    )
    .await
    .unwrap();
    let ack: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
    let ControlServerMessage::HandshakeAck(ack) = ack else {
        panic!("期望 HandshakeAck");
    };
    assert_eq!(
        ack.initial_state.tracking_telemetry.tracking_hz, 0.0,
        "无真实位姿帧时即使已授权也必须上报 0.0 Hz"
    );

    // 3) 响应多轮服务端出站 ClockSyncRequest：前 8 轮稳定建立 +30s 基线锚点（跳过早期低 RTT 锚定窗口），
    //    随后 36 轮持续漂移 +2.5ms（滑出 16 样本窗口并完成 EWMA 平滑收敛）
    let mut answered = 0u32;
    tokio::time::timeout(Duration::from_secs(5), async {
        while answered < 44 {
            let f = hmd.recv_frame().await;
            if f.channel != CHANNEL_CH0 {
                continue;
            }
            if let Ok(Ch0Packet::Request { cmd, seq, payload }) = Ch0Packet::decode(&f.payload)
                && cmd == CMD_CLOCK_SYNC
            {
                let req = ClockSyncRequest::decode(payload.as_ref()).unwrap();
                let now_mono_us = MonotonicNs::now_non_negative_us();
                assert!(
                    req.client_send_us.abs_diff(now_mono_us) < 2_000_000,
                    "出站 t1 必须在单调时钟域内，req.t1={}, now_mono_us={now_mono_us}",
                    req.client_send_us
                );
                let extra_drift_us = if answered < 8 { 0 } else { 2_500 };
                let t2 = req
                    .client_send_us
                    .saturating_add(30_000_000)
                    .saturating_add(extra_drift_us);
                let t3 = t2.saturating_add(20);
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
                answered += 1;
            }
        }
    })
    .await
    .expect("应完成多轮出站 ClockSync 同步");

    let mut saw_drift = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !saw_drift {
            let msg: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
            if let ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
                telemetry,
                ..
            }) = msg
            {
                assert_eq!(
                    telemetry.tracking_hz, 0.0,
                    "仍无位姿帧时 tracking_hz 必须为 0.0"
                );
                if telemetry.clock_synced
                    && (telemetry.clock_drift_ns - 2_500_000).abs() < 1_000_000
                    && (telemetry.aligned_offset_ns - 30_002_500_000).abs() < 2_000_000
                    && telemetry.residual_offset_ns.abs() < 1_000_000
                {
                    saw_drift = true;
                }
            }
        }
    })
    .await
    .expect("应收到经 EWMA 收敛后相对首包基线约 +2.5ms 的时钟同步漂移与对齐残余偏移");

    // 4) 写入新鲜位姿帧 -> tracking_hz 恢复 90.0 Hz；写入过期（>1s）位姿帧 -> tracking_hz 回落 0.0 Hz
    let g = agent.media_gate.current_authorized_gen();
    agent.shm_writer.publish_pose(
        g,
        &PoseFrameData {
            sample_time: MonotonicNs::now(),
            ..PoseFrameData::default()
        },
    );
    let (rev_tx, rev_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::PublishSnapshotNow(rev_tx))
        .await
        .unwrap();
    let _ = rev_rx.await.unwrap();
    assert!(
        (agent.state_rx.borrow().tracking_telemetry.tracking_hz - 90.0).abs() < 0.1,
        "收到新鲜位姿帧后应上报 90.0 Hz"
    );

    agent.shm_writer.publish_pose(
        g,
        &PoseFrameData {
            sample_time: MonotonicNs::now().saturating_add_ns(-2_500_000_000),
            ..PoseFrameData::default()
        },
    );
    let (rev_tx2, rev_rx2) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::PublishSnapshotNow(rev_tx2))
        .await
        .unwrap();
    let _ = rev_rx2.await.unwrap();
    assert_eq!(
        agent.state_rx.borrow().tracking_telemetry.tracking_hz,
        0.0,
        "位姿超过 1s 失活窗口后 tracking_hz 必须回落 0.0"
    );

    // 5) 会话断开时重置时钟同步态与漂移
    hmd.send_ch1(&Ch1EventEnvelope::PreAuth(
        PreAuthCh1Event::DisconnectRequest(Box::new(DisconnectFromPeerDeviceRequest {
            hmd_device_info: None,
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            reason: None,
        })),
    ))
    .await;
    let _ = hmd.recv_next_ch1().await;
    let snap = agent.state_rx.borrow().clone();
    assert!(!snap.tracking_telemetry.clock_synced);
    assert_eq!(snap.tracking_telemetry.clock_drift_ns, 0);
    assert_eq!(snap.tracking_telemetry.tracking_hz, 0.0);

    agent.shutdown().await;
}

// =============================================================================
// 6. 修复 2：无活跃推流门控丢弃 streaming_qos_sample；有活跃推流时 ClockSync 不冲零码率
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qos_rx_kbps_gated_by_active_video_stream_and_clock_sync_never_zeroes_bitrate() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_runtime_config(&tmp);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        confirm_wireless_connect: false,
        ..HostConnectPolicy::default()
    });
    cfg.ch0_keepalive_interval = Duration::from_millis(80);
    cfg.host_capabilities_override = Some(HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::Hevc],
            vulkan_external_memory_dma_buf: true,
            vulkan_external_memory_opaque_fd: false,
            vulkan_external_semaphore_fd: true,
        },
        ..HostCapabilities::default()
    });
    cfg.virtual_display_provider = Some(Arc::new(
        in_memory_vdisp::InMemoryVirtualOutputProvider::new(),
    ));

    let agent = start_agent_runtime(cfg).await.unwrap();
    let gui_stream = UnixStream::connect(agent.runtime_paths.gui_socket())
        .await
        .unwrap();
    let (mut gui_r, mut gui_w) = gui_stream.into_split();
    write_control_frame(
        &mut gui_w,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }),
    )
    .await
    .unwrap();
    let _: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();

    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_test0002", 2).await;
    let _ = hmd.apply_permission("").await;
    hmd.send_connect_request().await;
    let _ = hmd.recv_next_ch1().await;
    let _ = hmd.recv_next_ch1().await;

    // 1) 无活跃视频推流时发送 streaming_qos_sample(661_900 kbps) -> 必须被丢弃，不向 GUI 上报非零码率
    let qos_json = r#"{"command":"streaming_qos_sample","final_rx_kbps":661900,"statistic":"instant","window_ms":0,"connection_type":"wifi"}"#;
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DynamicCommand(
        DynamicCommandEvent {
            command: qos_json.to_owned(),
        },
    )))
    .await;

    // 响应一轮 ClockSync，确保 RTT 经 TrackingTelemetry 送达且无非零 LinkTelemetry 泄漏
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let f = hmd.recv_frame().await;
            if f.channel == CHANNEL_CH0
                && let Ok(Ch0Packet::Request { cmd, seq, payload }) = Ch0Packet::decode(&f.payload)
                && cmd == CMD_CLOCK_SYNC
            {
                let req = ClockSyncRequest::decode(payload.as_ref()).unwrap();
                let t2 = MonotonicNs::now_non_negative_us();
                hmd.send_ch0(&build_clock_sync_response(
                    seq,
                    &pico_protocol::messages::ClockSyncResponse {
                        seq: req.seq,
                        client_send_us: req.client_send_us,
                        server_recv_us: t2,
                        server_send_us: t2.saturating_add(10),
                    },
                ))
                .await;
                break;
            }
        }
    })
    .await
    .unwrap();

    let mut saw_synced_tracking = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !saw_synced_tracking {
            let msg: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
            match msg {
                ControlServerMessage::Diagnostic(DiagnosticFrame::LinkTelemetry {
                    rx_kbps,
                    ..
                }) => {
                    assert_eq!(
                        rx_kbps, 0,
                        "无活跃视频推流会话时不得上报 streaming_qos_sample 码率，实际 rx_kbps={rx_kbps}"
                    );
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
                    telemetry,
                    ..
                }) if telemetry.clock_synced => {
                    saw_synced_tracking = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("应经 TrackingTelemetry 收到时钟同步与 RTT");

    // 2) 启动视频显示推流会话（StartDisplayStreamingRequest 成功）-> 此时 streaming_qos_sample 正常上报
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "req-vdisp-stream".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    let disp_id = match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            r.display_info.unwrap().display_id
        }
        other => panic!("期望 AddVirtualDisplayResponse, 实际: {other:?}"),
    };
    let _ = hmd.recv_next_ch1().await; // UpdateDisplay(add=true)

    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(
            pico_protocol::messages::StartDisplayStreamingRequest {
                request_id: "req-start-stream".to_owned(),
                streaming_params: vec![pico_protocol::messages::DisplayStreamingParam {
                    display_id: disp_id.clone(),
                    resolution: Some(DisplayResolution {
                        width: 2560.0,
                        height: 1440.0,
                        scale: 1.0,
                    }),
                    frame_rate: 90,
                    bitrate_kbps: 150_000,
                    reason: None,
                    capture_resolution: None,
                }],
            },
        ),
    ))
    .await;
    // 阶段 2 S09 规范：PC 紧邻连发 SetStreamingSessionParamRequest(桌面态) + StartDisplayStreamingResponse(Success)
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(session_req)) => {
            assert_eq!(session_req.action_type, 1);
            let sp = session_req.session_param.expect("应携带 SessionParam");
            assert_eq!(sp.video_tracks.len(), 1);
            assert_eq!(sp.video_tracks[0].display_or_eye_name, disp_id);
        }
        other => panic!("期望 SetStreamingSessionParamRequest, 实际: {other:?}"),
    }
    match hmd.recv_next_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(resp)) => {
            assert_eq!(resp.result.unwrap().result_code, 0);
        }
        other => panic!("期望 StartDisplayStreamingResponse(Success), 实际: {other:?}"),
    }

    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DynamicCommand(
        DynamicCommandEvent {
            command: r#"{"command":"streaming_qos_sample","final_rx_kbps":145000}"#.to_owned(),
        },
    )))
    .await;

    let mut saw_active_rx = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !saw_active_rx {
            let msg: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
            if let ControlServerMessage::Diagnostic(DiagnosticFrame::LinkTelemetry {
                rx_kbps: 145_000,
                ..
            }) = msg
            {
                saw_active_rx = true;
            }
        }
    })
    .await
    .expect("活跃推流期间应收到 rx_kbps = 145_000");

    // 3) 活跃推流期间再完成一轮 ClockSyncResponse -> 绝不能向 GUI 推送 rx_kbps = 0 冲零码率
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let f = hmd.recv_frame().await;
            if f.channel == CHANNEL_CH0
                && let Ok(Ch0Packet::Request { cmd, seq, payload }) = Ch0Packet::decode(&f.payload)
                && cmd == CMD_CLOCK_SYNC
            {
                let req = ClockSyncRequest::decode(payload.as_ref()).unwrap();
                let t2 = MonotonicNs::now_non_negative_us();
                hmd.send_ch0(&build_clock_sync_response(
                    seq,
                    &pico_protocol::messages::ClockSyncResponse {
                        seq: req.seq,
                        client_send_us: req.client_send_us,
                        server_recv_us: t2,
                        server_send_us: t2.saturating_add(15),
                    },
                ))
                .await;
                break;
            }
        }
    })
    .await
    .unwrap();

    let mut saw_followup_tracking = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !saw_followup_tracking {
            let msg: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
            match msg {
                ControlServerMessage::Diagnostic(DiagnosticFrame::LinkTelemetry {
                    rx_kbps: 0,
                    ..
                }) => {
                    panic!("活跃推流期间 ClockSyncResponse 绝不能推送 rx_kbps = 0 冲零接收码率");
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
                    telemetry,
                    ..
                }) if telemetry.clock_synced => {
                    saw_followup_tracking = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("活跃推流期间 ClockSyncResponse 应继续通过 TrackingTelemetry 刷新 RTT 且不冲零码率");

    // 4) 关闭活跃推流虚拟屏后，码率应归零回退为无活跃流状态
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(
        CloseDisplayRequest {
            request_id: "req-close-stream".to_owned(),
            display_id: vec![disp_id],
        },
    )))
    .await;
    let _ = hmd.recv_next_ch1().await;
    let _ = hmd.recv_next_ch1().await;

    let mut saw_zero_after_close = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !saw_zero_after_close {
            let msg: ControlServerMessage = read_control_frame(&mut gui_r).await.unwrap();
            if let ControlServerMessage::Diagnostic(DiagnosticFrame::LinkTelemetry {
                rx_kbps: 0,
                ..
            }) = msg
            {
                saw_zero_after_close = true;
            }
        }
    })
    .await
    .expect("关闭活跃推流显示器后应归零 rx_kbps");

    agent.shutdown().await;
}
