use std::time::{Duration, Instant};

use pico_agent::host_input_capture::{EdgeEntryInfo, HostInputCaptureEvent, OuterScreenEdge};
use pico_ipc::control::ControlCommand;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event};
use pico_protocol::input::evdev::BTN_LEFT;
use pico_protocol::messages::{
    DisplayResolution, DisplayStreamingParam, InputDeviceEvent, LaunchSteamVrRequest,
    MOTION_ACTION_HOVER_ENTER, MOTION_ACTION_HOVER_EXIT, MOTION_ACTION_HOVER_MOVE,
    MOTION_ACTION_MOVE, MotionEvent, PchActiveEvent, PchRequestEvent, StartDisplayStreamingRequest,
    StartSteamVrStreamingRequest, StopDisplayStreamingRequest, XrShellInputButtonEvent,
};

use super::daemon_harness::*;

// =============================================================================
// 6. Handover RTT Bounded FIFO Queue (0 Dropped Frames) & Timeout / Reject Rollback
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_core_handover_rtt_fifo_queue_zero_frame_loss_and_timeout_rollback() {
    let (mut core, mut peer, cap_state, cap_rx, _desktop_ops) =
        make_authorized_core("fifo-rtt", false, false).await;
    // Start desktop streaming so passive outer-edge push is armed in State A.
    peer.send_auth(
        &mut core,
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "fifo_start_desk".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "123456789".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 15_000,
                reason: None,
                capture_resolution: None,
            }],
        }),
    );
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;

    // 1) EdgePushTriggered -> PCHRequestEvent::enter; events during RTT queue in exact FIFO order!
    cap_state.lock().unwrap().pch_active = true;
    core.handle_host_input_capture_event(HostInputCaptureEvent::EdgePushTriggered(EdgeEntryInfo {
        display_id: "123456789".to_owned(),
        edge: OuterScreenEdge::Right,
        norm_x: 1.0,
        norm_y: 0.4,
    }));

    let req_frames = peer.drain_ch1(Duration::from_millis(200)).await;
    assert!(req_frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
            active: true,
            cursor_screen_object_id: 123456789,
            mouse_position_x,
            mouse_position_y,
        })) if (*mouse_position_x - 1.0).abs() < 0.01 && (*mouse_position_y - 0.4).abs() < 0.01
    )));

    // Feed motion + click + wheel while awaiting headset PCHActiveEvent(true)
    let ev_move = InputDeviceEvent::mouse_move_relative(15.0, -5.0);
    let ev_down = InputDeviceEvent::mouse_button_evdev(BTN_LEFT, true).unwrap();
    let ev_up = InputDeviceEvent::mouse_button_evdev(BTN_LEFT, false).unwrap();
    let ev_wheel = InputDeviceEvent::mouse_scroll(0.0, 100.0);
    for ev in [&ev_move, &ev_down, &ev_up, &ev_wheel] {
        core.handle_host_input_capture_event(HostInputCaptureEvent::InputDevice(ev.clone()));
    }
    assert!(
        peer.drain_ch1(Duration::from_millis(50)).await.is_empty(),
        "events during handshake RTT must wait in FIFO queue until PCHActiveEvent(true)"
    );

    // Headset confirms PCHActiveEvent(true) -> PC echoes PCHActiveEvent(true) + flushes ALL 4 queued events in order!
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    let mut flushed = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(1);
    while flushed.len() < 5 && Instant::now() < deadline {
        flushed.extend(peer.drain_ch1(Duration::from_millis(50)).await);
    }
    assert!(matches!(
        flushed.first(),
        Some(Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
            PchActiveEvent { active: true, .. }
        )))
    ));
    let flushed_inputs: Vec<InputDeviceEvent> = flushed[1..]
        .iter()
        .filter_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)) => Some(ev.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        flushed_inputs,
        vec![
            ev_move.clone(),
            ev_down.clone(),
            ev_up.clone(),
            ev_wheel.clone()
        ],
        "FIFO queue must flush all buffered deltas, clicks, and wheel events with 0 dropped frames"
    );

    // Exit cleanly via headset PCHActiveEvent(false) (asymmetric: NEVER echo PCHActive/PCHRequest!)
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: false,
            show_cursor: false,
        }),
    );
    pump_cap_rx(&mut core, &cap_rx, Duration::from_millis(150)).await;
    let exit_frames = peer.drain_ch1(Duration::from_millis(80)).await;
    assert!(
        !exit_frames.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(_))
                | Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(_))
        )),
        "headset PCHActiveEvent(false) must NEVER be echoed; got {exit_frames:?}"
    );
    assert!(!cap_state.lock().unwrap().pch_active);

    // 2) Handover timeout rollback clears queued events and releases grab!
    core.set_pch_handover_timeout(Duration::from_millis(30));
    tokio::time::sleep(Duration::from_millis(450)).await;
    cap_state.lock().unwrap().pch_active = true;
    core.handle_host_input_capture_event(HostInputCaptureEvent::EdgePushTriggered(EdgeEntryInfo {
        display_id: "123456789".to_owned(),
        edge: OuterScreenEdge::Right,
        norm_x: 1.0,
        norm_y: 0.5,
    }));
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;
    core.handle_host_input_capture_event(HostInputCaptureEvent::InputDevice(ev_move.clone()));
    assert!(core.next_pch_handover_deadline().is_some());

    tokio::time::sleep(Duration::from_millis(45)).await;
    assert!(core.check_pch_handover_timeout());
    pump_cap_rx(&mut core, &cap_rx, Duration::from_millis(150)).await;
    let rolled_back = peer.drain_ch1(Duration::from_millis(150)).await;
    assert!(rolled_back.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
            active: false,
            ..
        }))
    )));
    assert!(!cap_state.lock().unwrap().pch_active);

    // Subsequent fresh PCHActiveEvent(true) must NOT flush stale events from timed-out handover!
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    let fresh = peer.drain_ch1(Duration::from_millis(100)).await;
    assert_eq!(
        fresh.len(),
        1,
        "stale queued events must have been cleared on timeout"
    );
    assert!(matches!(
        &fresh[0],
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent { active: true, .. }))
    ));
}

// =============================================================================
// 7. Three Native Entries, Live `paint_cursors` Toggle & Unified 3D Reflection
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_core_three_native_entries_live_paint_cursors_and_unified_3d_reflection() {
    // Entry 2a: auto_km_reverse_control = true MUST follow official S01_r02 / S09 / S10 wire order:
    // deliver `"autoKmReverseControl":true` in ConnectToExternalDeviceResponse WITHOUT unilaterally
    // grabbing the host physical mouse or sending an unrequested PCHActiveEvent(true) while the
    // headset may still be on a VR launcher / guardian / dialog screen; enter State B & echo
    // PCHActiveEvent(true) immediately once the headset sends PCHActiveEvent(true) (S01_r02 f#100->101).
    let (mut core_auto, mut peer_auto, cap_auto, _rx_auto, _) =
        make_authorized_core("auto-km", true, false).await;
    assert!(
        !core_auto.is_pch_control_engaged(),
        "PC must not unilaterally grab host mouse before headset sends PCHActiveEvent(true)"
    );
    assert!(core_auto.effective_desktop_paint_cursors());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!cap_auto.lock().unwrap().pch_active);
    let auto_init_frames = peer_auto.drain_ch1(Duration::from_millis(80)).await;
    assert!(
        !auto_init_frames.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent { active: true, .. }))
        )),
        "PC must never emit unrequested PCHActiveEvent(true) on connect"
    );
    assert!(
        auto_init_frames.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(resp))
                if resp.config_json_str.contains("\"autoKmReverseControl\":true")
        )),
        "ConnectToExternalDeviceResponse must carry autoKmReverseControl:true"
    );
    // Headset becomes ready and sends PCHActiveEvent(true) -> PC enters State B & echoes immediately!
    peer_auto.send_auth(
        &mut core_auto,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    assert!(core_auto.is_pch_control_engaged());
    assert!(!core_auto.effective_desktop_paint_cursors());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(cap_auto.lock().unwrap().pch_active);
    assert!(!cap_auto.lock().unwrap().kbd_forward);
    let auto_echo_frames = peer_auto.drain_ch1(Duration::from_millis(80)).await;
    assert!(auto_echo_frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent { active: true, .. }))
    )));

    // Entry 2b: pure KM-only session (is_only_km_reverse_control = true) initiates standard 3-step
    // handshake (`PCHRequestEvent::enter` + 2s timeout rollback guard, ZERO premature mouse grab
    // before confirmation) and enters State B upon receiving headset `PCHActiveEvent(true)`!
    let (mut core_km_only, mut peer_km, cap_km, _rx_km, _) =
        make_authorized_core("km-only", false, true).await;
    assert!(core_km_only.is_pch_control_engaged());
    assert!(
        core_km_only.next_pch_handover_deadline().is_some(),
        "PC-initiated KM-only handover must arm the 2s timeout rollback deadline"
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !cap_km.lock().unwrap().pch_active,
        "physical mouse must NOT be grabbed before headset confirms PCHActiveEvent(true)"
    );
    let km_req_frames = peer_km.drain_ch1(Duration::from_millis(80)).await;
    assert!(km_req_frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
            active: true,
            ..
        }))
    )));
    peer_km.send_auth(
        &mut core_km_only,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(cap_km.lock().unwrap().pch_active);
    let km_echo_frames = peer_km.drain_ch1(Duration::from_millis(80)).await;
    assert!(km_echo_frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent { active: true, .. }))
    )));

    // Entry 2c: Toggling `UpdateConnectPolicy(auto_km = true)` from GUI while idle (no active
    // desktop stream) sends `ChangeConfigEvent` ONLY and never grabs the mouse; toggling during
    // an active desktop stream sends `ChangeConfigEvent` FIRST, then `PCHRequestEvent::enter`
    // with 2s timeout auto-rollback if the headset does not answer!
    let (mut core_toggle, mut peer_toggle, cap_toggle, _rx_toggle, _) =
        make_authorized_core("toggle-auto-km", false, false).await;
    let _ = peer_toggle.drain_ch1(Duration::from_millis(80)).await;
    core_toggle
        .execute_control_command(
            None,
            ControlCommand::UpdateConnectPolicy {
                confirm_wireless_connect: false,
                auto_connect: false,
                auto_km_reverse_control: true,
            },
        )
        .unwrap();
    assert!(!core_toggle.is_pch_control_engaged());
    assert!(!cap_toggle.lock().unwrap().pch_active);
    let idle_toggle_frames = peer_toggle.drain_ch1(Duration::from_millis(80)).await;
    assert!(idle_toggle_frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(cfg))
            if cfg.config_json_string.contains("\"autoKmReverseControl\":true")
    )));
    assert!(!idle_toggle_frames.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(_))
            | Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(_))
    )));
    // Reset to false, start desktop stream, then toggle auto_km = true -> ChangeConfig BEFORE PchRequest(enter) + timeout rollback!
    core_toggle
        .execute_control_command(
            None,
            ControlCommand::UpdateConnectPolicy {
                confirm_wireless_connect: false,
                auto_connect: false,
                auto_km_reverse_control: false,
            },
        )
        .unwrap();
    peer_toggle.send_auth(
        &mut core_toggle,
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "start_toggle_desk".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "123456789".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 15_000,
                reason: None,
                capture_resolution: None,
            }],
        }),
    );
    let _ = peer_toggle.drain_ch1(Duration::from_millis(80)).await;
    core_toggle.set_pch_handover_timeout(Duration::from_millis(40));
    core_toggle
        .execute_control_command(
            None,
            ControlCommand::UpdateConnectPolicy {
                confirm_wireless_connect: false,
                auto_connect: false,
                auto_km_reverse_control: true,
            },
        )
        .unwrap();
    assert!(core_toggle.next_pch_handover_deadline().is_some());
    assert!(
        !cap_toggle.lock().unwrap().pch_active,
        "GUI mouse click must never be pre-grabbed before headset PCHActiveEvent(true)"
    );
    let active_toggle_frames = peer_toggle.drain_ch1(Duration::from_millis(80)).await;
    let change_cfg_pos = active_toggle_frames
        .iter()
        .position(|e| matches!(e, Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(_))))
        .expect("must emit ChangeConfigEvent");
    let pch_req_pos = active_toggle_frames
        .iter()
        .position(|e| {
            matches!(
                e,
                Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
                    active: true,
                    ..
                }))
            )
        })
        .expect("must emit PCHRequestEvent(enter) during active desktop stream");
    assert!(
        change_cfg_pos < pch_req_pos,
        "ChangeConfigEvent must be sent BEFORE PCHRequestEvent(enter)"
    );
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(core_toggle.check_pch_handover_timeout());
    assert!(!core_toggle.is_pch_control_engaged());
    core_toggle.stop_all_wireless_streaming();

    // Entry 1 + live desktop video `paint_cursors` toggle + multi-display 90Hz reflection
    let (mut core, mut peer, cap_state, cap_rx, desktop_ops) =
        make_authorized_core("paint-cursors-s09", false, false).await;
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;

    // Start desktop stream (State A -> paint_cursors starts TRUE in capture config)
    peer.send_auth(
        &mut core,
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "start_desk_1".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "123456789".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 15_000,
                reason: None,
                capture_resolution: None,
            }],
        }),
    );
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;
    assert!(core.effective_desktop_paint_cursors());
    let (cfg_a, _, _) = core
        .prepare_desktop_stream_capture_source(1, "123456789", false)
        .unwrap();
    assert!(cfg_a.paint_cursors);

    // Enter State B via headset PCHActiveEvent(true) -> paint_cursors flips FALSE
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    assert!(core.is_pch_control_engaged());
    assert!(!core.effective_desktop_paint_cursors());
    let (cfg_b, _, _) = core
        .prepare_desktop_stream_capture_source(1, "123456789", false)
        .unwrap();
    assert!(!cfg_b.paint_cursors);
    let _ = peer.drain_ch1(Duration::from_millis(80)).await;
    desktop_ops.lock().unwrap().clear();

    // Traverse physical display ("123456789") AND virtual extended display ("987654321") at 90Hz:
    // ZERO PCH exits, exact [0.0, 1.0] coordinates & reflected clicks delivered to DesktopInputInjector!
    for (disp, nx, ny) in [("123456789", 0.0, 0.0), ("987654321", 1.0, 1.0)] {
        peer.send_auth(
            &mut core,
            AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
                sample_time_ms: 1000,
                source_type: 99,
                button_id: 0,
                active: true,
            }),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::Motion(MotionEvent {
                hmd_timestamp_ms: 1005,
                display_id: disp.to_owned(),
                source_or_tool_type: 7,
                action: MOTION_ACTION_HOVER_ENTER,
                norm_x: nx,
                norm_y: ny,
                axis_type: 0,
                axis_value: 0,
            }),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::Motion(MotionEvent {
                hmd_timestamp_ms: 1016,
                display_id: disp.to_owned(),
                source_or_tool_type: 7,
                action: MOTION_ACTION_HOVER_MOVE,
                norm_x: nx,
                norm_y: ny,
                axis_type: 0,
                axis_value: 0,
            }),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::InputDevice(InputDeviceEvent::mouse_button(
                pico_protocol::input::MOUSE_BTN_LEFT,
                true,
            )),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::Motion(MotionEvent {
                hmd_timestamp_ms: 1027,
                display_id: disp.to_owned(),
                source_or_tool_type: 7,
                action: MOTION_ACTION_MOVE,
                norm_x: 0.5,
                norm_y: 0.5,
                axis_type: 0,
                axis_value: 0,
            }),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::InputDevice(InputDeviceEvent::mouse_button(
                pico_protocol::input::MOUSE_BTN_LEFT,
                false,
            )),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::Motion(MotionEvent {
                hmd_timestamp_ms: 1038,
                display_id: disp.to_owned(),
                source_or_tool_type: 7,
                action: MOTION_ACTION_HOVER_EXIT,
                norm_x: 0.5,
                norm_y: 0.5,
                axis_type: 0,
                axis_value: 0,
            }),
        );
        peer.send_auth(
            &mut core,
            AuthCh1Event::XrShellInputButton(XrShellInputButtonEvent {
                sample_time_ms: 1039,
                source_type: 99,
                button_id: 0,
                active: false,
            }),
        );
    }

    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(core.is_pch_control_engaged());
    assert!(cap_state.lock().unwrap().pch_active);
    assert!(
        peer.drain_ch1(Duration::from_millis(50)).await.is_empty(),
        "0 PCH mode transitions permitted across arbitrary physical/virtual 3D desktop windows"
    );
    {
        let ops = desktop_ops.lock().unwrap();
        assert!(ops.contains(&DesktopOp::MotionAbs("123456789".to_owned(), 0, 0)));
        assert!(ops.contains(&DesktopOp::MotionAbs("987654321".to_owned(), 1000, 1000)));
        assert!(ops.contains(&DesktopOp::Button(BTN_LEFT, true)));
        assert!(ops.contains(&DesktopOp::Button(BTN_LEFT, false)));
    }

    // Exit paths restore embedded video cursor (`paint_cursors == true`) and release capture:
    // Exit via StopDisplayStreamingRequest
    peer.send_auth(
        &mut core,
        AuthCh1Event::StopDisplayStreamingRequest(StopDisplayStreamingRequest {
            request_id: "stop_desk_1".to_owned(),
            reason_or_flag: 0,
            display_id: "123456789".to_owned(),
        }),
    );
    pump_cap_rx(&mut core, &cap_rx, Duration::from_millis(150)).await;
    assert!(!core.is_pch_control_engaged());
    assert!(core.effective_desktop_paint_cursors());

    // Re-enter State B, then enter VR 6DoF game mode -> exits PCH & restores paint_cursors
    peer.send_auth(
        &mut core,
        AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }),
    );
    assert!(core.is_pch_control_engaged());
    assert!(!core.effective_desktop_paint_cursors());
    peer.send_auth(
        &mut core,
        AuthCh1Event::LaunchSteamVrRequest(LaunchSteamVrRequest {
            request_id: "vr_launch".to_owned(),
        }),
    );
    peer.send_auth(
        &mut core,
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "vr_start".to_owned(),
        }),
    );
    pump_cap_rx(&mut core, &cap_rx, Duration::from_millis(150)).await;
    assert!(!core.is_pch_control_engaged());
    assert!(core.effective_desktop_paint_cursors());
    assert!(!cap_state.lock().unwrap().pch_active);
}
