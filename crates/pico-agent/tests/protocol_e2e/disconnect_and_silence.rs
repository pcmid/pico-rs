use std::sync::Arc;
use std::time::Duration;

use crate::harness::*;
use pico_agent::gui_ipc::{read_control_frame, write_control_frame};
use pico_agent::runtime::start_agent_runtime;
use pico_ipc::control::{
    ConnectionStateView, ControlClientMessage, ControlCommand, ControlHandshake,
    ControlServerMessage, DiagnosticLogLevel, VerificationMode,
};
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event};
use pico_protocol::config::HostConnectPolicy;
use pico_protocol::frame::{CHANNEL_DEFAULT_PICO_CONNECT, try_decode_mux_frame};
use pico_protocol::messages::{CloseDisplayRequest, KeepAliveMessage, PicoConnectState};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpStream, UnixStream};

// =============================================================================
// 8. 审查回归：P1-1 快速重连位姿/帧数隔离、P1-4 停服异步排空业务断开帧、P2-2 空 display_id 门控
// =============================================================================

#[test]
fn session_disconnect_and_rapid_reconnect_within_1s_reset_pose_count_and_zero_hz() {
    use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
    use pico_ipc::shm::{
        MotionPoseState, PoseFrameData, Posef, Quatf, TrackingShmReader, TrackingShmWriter, Vec3f,
    };
    use std::os::fd::AsFd;

    let shm_writer = Arc::new(TrackingShmWriter::create("pico-rapid-reconnect").unwrap());
    let ro_fd = shm_writer.export_readonly_fd().unwrap();
    let shm_reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();
    let (mut core, _rx) = pico_agent::daemon_core::DaemonCore::new(Arc::clone(&shm_writer));

    // 1) 第 1 轮已授权会话发布新鲜位姿 -> 正常上报 90.0 Hz 与累计 1 帧
    let conn_1 = core.allocate_conn_id();
    let grant_1 = core.media_gate.grant();
    let g1 = grant_1.generation();
    let session_1 = AuthorizedSession::new(
        "PICO Space Pro".to_owned(),
        "192.168.51.16".to_owned(),
        grant_1,
        Arc::clone(&shm_writer),
    );
    core.replace_connection(ConnectionSlot::Authorized {
        conn_id: conn_1,
        session: session_1,
    });
    shm_writer.publish_pose(
        g1,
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
                        x: 0.42,
                        y: 1.65,
                        z: -0.3,
                    },
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: Vec3f::default(),
                flags: 0x0F,
            },
            ..PoseFrameData::default()
        },
    );
    let view_r1 = core.build_tracking_telemetry_view();
    assert!(view_r1.hmd_online);
    assert_eq!(view_r1.published_pose_count, 1);
    assert!(view_r1.tracking_hz > 89.0);

    // 2) 断开会话：SHM 与 DaemonCore 遥测视图均归零 published_pose_count、清空最新位姿并归零 tracking_hz
    core.replace_connection(ConnectionSlot::Disconnected);
    assert_eq!(shm_reader.read_link_telemetry().session_gen, 0);
    assert_eq!(shm_reader.read_link_telemetry().published_pose_count, 0);
    assert!(shm_reader.read_latest_pose().is_none());
    let view_disc = core.build_tracking_telemetry_view();
    assert_eq!(view_disc.session_generation, 0);
    assert!(!view_disc.hmd_online);
    assert_eq!(view_disc.published_pose_count, 0);
    assert_eq!(view_disc.tracking_hz, 0.0);
    assert_eq!(view_disc.hmd_position, [0.0, 0.0, 0.0]);

    // 3) 1 秒内快速重连进入第 2 轮 Authorized（零新位姿）：绝不暴露第 1 轮旧位姿或假报 90.0 Hz
    let conn_2 = core.allocate_conn_id();
    let grant_2 = core.media_gate.grant();
    let g2 = grant_2.generation();
    let session_2 = AuthorizedSession::new(
        "PICO Space Pro".to_owned(),
        "192.168.51.16".to_owned(),
        grant_2,
        Arc::clone(&shm_writer),
    );
    core.replace_connection(ConnectionSlot::Authorized {
        conn_id: conn_2,
        session: session_2,
    });
    assert!(shm_reader.read_latest_pose().is_none());
    assert_eq!(shm_reader.read_link_telemetry().published_pose_count, 0);
    let view_r2_empty = core.build_tracking_telemetry_view();
    assert_eq!(view_r2_empty.session_generation, g2);
    assert!(!view_r2_empty.hmd_online);
    assert_eq!(view_r2_empty.published_pose_count, 0);
    assert_eq!(view_r2_empty.tracking_hz, 0.0);

    // 4) 第 2 轮发布新位姿后正常恢复
    shm_writer.publish_pose(
        g2,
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
                        x: -0.18,
                        y: 1.70,
                        z: 0.05,
                    },
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: Vec3f::default(),
                flags: 0x0F,
            },
            ..PoseFrameData::default()
        },
    );
    let view_r2 = core.build_tracking_telemetry_view();
    assert!(view_r2.hmd_online);
    assert_eq!(view_r2.published_pose_count, 1);
    assert!(view_r2.tracking_hz > 89.0);
    assert!((view_r2.hmd_position[0] - (-0.18)).abs() < 1e-6);
}

#[test]
fn mark_display_streaming_started_ignores_empty_display_ids() {
    use pico_agent::connection_slot::AuthorizedSession;
    use pico_agent::media_gate::MediaSessionGate;
    use pico_ipc::shm::TrackingShmWriter;

    let shm = Arc::new(TrackingShmWriter::create("pico-empty-display-id").unwrap());
    let gate = Arc::new(MediaSessionGate::new());
    let mut session = AuthorizedSession::new(
        "PICO Space Pro".to_owned(),
        "192.168.51.16".to_owned(),
        gate.grant(),
        shm,
    );

    // 全空 display_id 或空列表不得误开 video_streaming_active
    session.mark_display_streaming_started(&[]);
    assert!(!session.video_streaming_active);
    assert!(!session.has_active_video_stream());

    session.mark_display_streaming_started(&[String::new(), "".to_owned()]);
    assert!(!session.video_streaming_active);
    assert!(!session.has_active_video_stream());
    assert!(session.active_streaming_displays.is_empty());

    // 包含有效 display_id 时开启推流，且可被 CloseDisplayRequest 准确复位
    session.mark_display_streaming_started(&["".to_owned(), "pico_phys_0".to_owned()]);
    assert!(session.video_streaming_active);
    assert!(session.has_active_video_stream());
    assert_eq!(session.active_streaming_displays.len(), 1);

    let (_, stopped) = session.handle_close_display(&CloseDisplayRequest {
        request_id: "req-close-phys0".to_owned(),
        display_id: vec!["pico_phys_0".to_owned()],
    });
    assert!(stopped);
    assert!(!session.video_streaming_active);
    assert!(!session.has_active_video_stream());
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_agent_flushes_disconnect_and_wireless_reject_frames_to_peer_tcp() {
    async fn recv_all_ch1_until_eof(hmd: &mut MockHeadsetConn) -> Vec<Ch1EventEnvelope> {
        let mut events = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                while let Some(frame) = try_decode_mux_frame(&mut hmd.buf).unwrap() {
                    if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT {
                        events.push(decode_ch1_event(&frame.payload).unwrap());
                    }
                }
                let mut tmp = [0u8; 8192];
                match hmd.stream.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => hmd.buf.extend_from_slice(&tmp[..n]),
                    Err(_) => break,
                }
            }
        })
        .await
        .expect("等待模拟头显读完停服断开报文并收到 EOF 超时");
        events
    }

    // 场景 A：Authorized 连接态触发 ShutdownAgent -> 模拟头显 TCP 对端必须在关闭前真实收到 DisconnectFromPeerDeviceRequest
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = test_runtime_config(&tmp);
        cfg.initial_connect_policy = Some(HostConnectPolicy {
            confirm_wireless_connect: false,
            ..HostConnectPolicy::default()
        });
        let mut agent = start_agent_runtime(cfg).await.unwrap();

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
        hmd.complete_ch0_handshake("hmd_shut_auth", 1).await;
        let _ = hmd.apply_permission("").await;
        hmd.send_connect_request().await;
        let _ = hmd.recv_next_ch1().await; // ConnectResponse(Connected)
        let _ = hmd.recv_next_ch1().await; // UpdateGameEnvState

        write_control_frame(
            &mut gui_w,
            &ControlClientMessage::Request {
                request_id: 701,
                command: ControlCommand::ShutdownAgent,
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match read_control_frame::<_, ControlServerMessage>(&mut gui_r)
                    .await
                    .unwrap()
                {
                    ControlServerMessage::Response {
                        request_id: 701,
                        result,
                    } => {
                        assert!(result.is_ok());
                        break;
                    }
                    _ => continue,
                }
            }
        })
        .await
        .expect("应先收到 ShutdownAgent 确认响应");

        tokio::time::timeout(Duration::from_secs(3), agent.wait_stopped())
            .await
            .expect("agent 应在停服排空后优雅退出");

        let ch1_events = recv_all_ch1_until_eof(&mut hmd).await;
        assert!(
            ch1_events.iter().any(|ev| matches!(
                ev,
                Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(_))
            )),
            "Authorized 态停服时头显 TCP 对端必须在关闭前收到 DisconnectFromPeerDeviceRequest，实际收到: {ch1_events:?}"
        );
    }

    // 场景 B：AwaitingWirelessConfirm 态触发 ShutdownAgent -> 模拟头显 TCP 对端必须在关闭前收到无线拒绝双帧
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = test_runtime_config(&tmp);
        cfg.initial_connect_policy = Some(HostConnectPolicy {
            confirm_wireless_connect: true,
            ..HostConnectPolicy::default()
        });
        let mut agent = start_agent_runtime(cfg).await.unwrap();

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
        hmd.complete_ch0_handshake("hmd_shut_wait", 1).await;
        let _ = hmd.apply_permission("").await;
        hmd.send_connect_request().await;

        let mut state_rx = agent.state_rx.clone();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(
                    state_rx.borrow().connection_state,
                    ConnectionStateView::AwaitingWirelessConfirm(_)
                ) {
                    break;
                }
                state_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("应进入 AwaitingWirelessConfirm 状态");

        write_control_frame(
            &mut gui_w,
            &ControlClientMessage::Request {
                request_id: 702,
                command: ControlCommand::ShutdownAgent,
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match read_control_frame::<_, ControlServerMessage>(&mut gui_r)
                    .await
                    .unwrap()
                {
                    ControlServerMessage::Response {
                        request_id: 702,
                        result,
                    } => {
                        assert!(result.is_ok());
                        break;
                    }
                    _ => continue,
                }
            }
        })
        .await
        .expect("应先收到 ShutdownAgent 确认响应");

        tokio::time::timeout(Duration::from_secs(3), agent.wait_stopped())
            .await
            .expect("agent 应在停服排空后优雅退出");

        let ch1_events = recv_all_ch1_until_eof(&mut hmd).await;
        let saw_reject_resp = ch1_events.iter().any(|ev| {
            matches!(
                ev,
                Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(resp))
                    if resp.result.as_ref().is_some_and(|r| r.result_code != 0)
                        && resp.state_type == PicoConnectState::Idle.as_i32()
            )
        });
        let saw_idle_state = ch1_events.iter().any(|ev| {
            matches!(
                ev,
                Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(ev))
                    if ev.state_type == PicoConnectState::Idle.as_i32()
            )
        });
        assert!(
            saw_reject_resp && saw_idle_state,
            "AwaitingWirelessConfirm 态停服时头显 TCP 对端必须在关闭前收到无线拒绝双帧（ConnectResponse(Failed, Idle) + UpdateDeviceState(Idle)），实际收到: {ch1_events:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_inbound_silence_timeout_disconnects_and_releases_inputs_while_active_traffic_stays_connected()
 {
    use pico_agent::desktop_input::{DesktopInputBackend, DesktopInputTier, DisplayTargetGeometry};
    use pico_agent::host_input_capture::{
        CustomHostCaptureBackend, HostCaptureDeactivateReason, HostInputCaptureEvent,
        HostInputEventSink,
    };
    use pico_protocol::ch0::build_keep_alive_request;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Default)]
    struct TimeoutTestCaptureState {
        active: AtomicBool,
        session_ready: AtomicBool,
    }
    struct TimeoutTestCaptureBackend {
        state: Arc<TimeoutTestCaptureState>,
        sink_slot: Arc<std::sync::Mutex<Option<Arc<dyn HostInputEventSink>>>>,
    }
    impl CustomHostCaptureBackend for TimeoutTestCaptureBackend {
        fn on_attach_sink(&mut self, sink: Arc<dyn HostInputEventSink>) {
            *self.sink_slot.lock().unwrap() = Some(sink);
        }
        fn on_configure_edge_push(&mut self, enabled: bool) {
            self.state.session_ready.store(enabled, Ordering::Release);
        }
        fn on_enter_pch(&mut self, _keyboard_forward: bool, _sink: &dyn HostInputEventSink) {
            self.state.active.store(true, Ordering::Release);
        }
        fn on_exit_pch(
            &mut self,
            _remote: bool,
            reason: HostCaptureDeactivateReason,
            sink: &dyn HostInputEventSink,
        ) {
            self.state.active.store(false, Ordering::Release);
            sink.emit(HostInputCaptureEvent::Deactivated {
                reason,
                released_buttons: Vec::new(),
                released_keys: Vec::new(),
                emit_keyboard_reset: false,
                emit_pch_inactive: false,
            });
        }
    }

    struct CountingReleaseDesktopInput {
        release_all_calls: Arc<AtomicUsize>,
    }
    impl DesktopInputBackend for CountingReleaseDesktopInput {
        fn tier(&self) -> DesktopInputTier {
            DesktopInputTier::Custom
        }
        fn update_displays(&mut self, _displays: &[DisplayTargetGeometry]) {}
        fn motion_absolute(
            &mut self,
            _display_id: &str,
            _norm_x: f32,
            _norm_y: f32,
        ) -> Result<(), String> {
            Ok(())
        }
        fn motion_relative(&mut self, _dx: f32, _dy: f32) -> Result<(), String> {
            Ok(())
        }
        fn pointer_button(&mut self, _evdev_button: u32, _pressed: bool) -> Result<(), String> {
            Ok(())
        }
        fn pointer_scroll(&mut self, _dx: f32, _dy: f32) -> Result<(), String> {
            Ok(())
        }
        fn key(&mut self, _evdev_key: u16, _pressed: bool) -> Result<(), String> {
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), String> {
            self.release_all_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let capture_state = Arc::new(TimeoutTestCaptureState::default());
    let timeout_pch_sink: Arc<std::sync::Mutex<Option<Arc<dyn HostInputEventSink>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let release_all_calls = Arc::new(AtomicUsize::new(0));
    let mut cfg = test_runtime_config(&tmp);
    cfg.ch0_keepalive_interval = Duration::from_millis(40);
    cfg.session_inbound_timeout = Duration::from_millis(240);
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: false,
        auto_connect: false,
        auto_km_reverse_control: true,
    });
    cfg.desktop_input_backend = Some(Box::new(CountingReleaseDesktopInput {
        release_all_calls: Arc::clone(&release_all_calls),
    }));
    cfg.host_input_capture_backend = Some(Box::new(TimeoutTestCaptureBackend {
        state: Arc::clone(&capture_state),
        sink_slot: Arc::clone(&timeout_pch_sink),
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();
    let tcp = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
    let mut hmd = MockHeadsetConn::new(tcp);
    hmd.complete_ch0_handshake("hmd_timeout_test", 1).await;
    let _ = hmd.apply_permission("").await;
    hmd.send_connect_request().await;
    let _ = hmd.recv_next_ch1().await;
    let _ = hmd.recv_next_ch1().await;

    // 1) Normal inbound Ch0 KeepAlive frames keep the session alive well past the 240ms threshold.
    for seq in 100..106 {
        tokio::time::sleep(Duration::from_millis(75)).await;
        let ka = build_keep_alive_request(
            seq,
            &KeepAliveMessage {
                timestamp_ms: seq as u64 * 100,
                service_id: "hmd_timeout_test".to_owned(),
                connection_id: "conn_live".to_owned(),
                service_version: pico_protocol::messages::DEFAULT_SERVICE_VERSION.to_owned(),
            },
        );
        hmd.send_ch0(&ka).await;
    }
    assert!(
        matches!(
            agent.state_rx.borrow().connection_state,
            ConnectionStateView::Authorized(_)
        ),
        "session with normal inbound frames MUST NOT falsely time out"
    );

    // 2) With auto_km_reverse_control=true, authorizing the session delivers the config in
    //    ConnectToExternalDeviceResponse WITHOUT unilaterally locking the host mouse before the
    //    headset sends PCHActiveEvent(true) (official S01_r02 f#100 -> f#101).
    let _timeout_sink = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(s) = timeout_pch_sink.lock().unwrap().clone() {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timeout capture backend must attach sink");
    assert!(
        !capture_state.active.load(Ordering::Acquire),
        "PC must not unilaterally grab host mouse before headset sends PCHActiveEvent(true)"
    );
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
        pico_protocol::messages::PchActiveEvent {
            active: true,
            show_cursor: false,
        },
    )))
    .await;
    let _ = hmd.recv_next_ch1().await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if capture_state.active.load(Ordering::Acquire) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("headset PCHActiveEvent(true) must enter State B on authorized session");

    let releases_before_timeout = release_all_calls.load(Ordering::Acquire);

    // Stop sending ANY frames from the headset while keeping the TCP stream object alive.
    let mut state_rx = agent.state_rx.clone();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(
                state_rx.borrow().connection_state,
                ConnectionStateView::Disconnected
            ) {
                break;
            }
            state_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("silent half-open session must be proactively disconnected on inbound timeout");

    // HostInputCapture must be released & desktop_input.release_all_pressed() must have executed!
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if !capture_state.active.load(Ordering::Acquire)
                && !capture_state.session_ready.load(Ordering::Acquire)
                && release_all_calls.load(Ordering::Acquire) > releases_before_timeout
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timeout teardown must release HostInputCapture and call desktop_input.release_all_pressed()");

    // Underlying TCP socket must be closed (peer observes EOF).
    let eof_reached = tokio::time::timeout(Duration::from_secs(1), async {
        let mut buf = [0u8; 256];
        loop {
            match hmd.stream.read(&mut buf).await {
                Ok(0) | Err(_) => return true,
                Ok(_) => continue,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        eof_reached,
        "half-open TCP socket must be closed by server on inbound timeout"
    );

    agent.shutdown().await;
}
