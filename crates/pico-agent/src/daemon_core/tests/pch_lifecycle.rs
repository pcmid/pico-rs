use std::time::Duration;

use pico_ipc::control::{ActiveStreamingMode, ControlCommand, VirtualDisplayDesc};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{
    CloseDisplayRequest, ConnectionType, InputDeviceEvent, MOTION_ACTION_HOVER_ENTER,
    MOTION_ACTION_HOVER_EXIT, MOTION_ACTION_HOVER_MOVE, MOTION_ACTION_MOVE, PchActiveEvent,
    PchRequestEvent, SessionActionType, SetStreamingSessionParamResponse,
};

use super::super::session_state::NegotiatedDesktopTrack;
use super::super::*;
use super::harness::{
    DAEMON_CORE_GPU_LOCK, PchTestHarness, RecordedTestDesktopOp, drain_outbound_ch1_envelopes,
    pump_capture_events, setup_authorized_core_for_pch_test, wait_mock_capture_cond,
};
use crate::connection_slot::ConnectionSlot;

#[tokio::test(flavor = "current_thread")]
async fn headset_pch_active_true_immediately_echoes_and_rejects_when_evdev_unavailable() {
    let PchTestHarness {
        mut core,
        mut out_rx,
        cap_log,
        sink_rx,
        ..
    } = setup_authorized_core_for_pch_test("pch-hmd-init", false, None, None);
    pump_capture_events(&mut core, &sink_rx, Duration::from_secs(2)).await;
    assert!(core.effective_desktop_paint_cursors());

    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert!(core.is_pch_control_engaged());
    assert!(!core.effective_desktop_paint_cursors());
    assert!(cap_log.lock().unwrap().active);
    assert!(!cap_log.lock().unwrap().kbd_forward);
    let sent = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        sent.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent { active: true, .. }))
        )),
        "headset-initiated PCHActiveEvent(true) must immediately echo PCHActiveEvent(true); got {sent:?}"
    );

    core.set_host_input_capture(None);
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    assert!(!core.is_pch_control_engaged());
    assert!(core.effective_desktop_paint_cursors());
    let rejected = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        rejected.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent {
                active: false,
                ..
            }))
        )),
        "when evdev capture is unavailable, PCHActiveEvent(true) must reply PCHActiveEvent(false); got {rejected:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn pch_exit_notifies_headset_when_last_desktop_stream_stops_or_closes() {
    let held_btn =
        InputDeviceEvent::mouse_button_evdev(pico_protocol::input::evdev::BTN_LEFT, false).unwrap();
    let held_key =
        InputDeviceEvent::keyboard_uinput(pico_protocol::input::evdev::KEY_LEFTCTRL, false);
    let PchTestHarness {
        mut core,
        mut out_rx,
        cap_log,
        sink_rx,
        ..
    } = setup_authorized_core_for_pch_test(
        "pch-stop-last-desktop",
        false,
        Some(held_btn.clone()),
        Some(held_key.clone()),
    );
    pump_capture_events(&mut core, &sink_rx, Duration::from_secs(2)).await;

    if let ConnectionSlot::Authorized { session, .. } = &mut core.connection {
        session.mark_display_streaming_started(&["123456789".to_owned()]);
        session.wireless.active_mode = ActiveStreamingMode::Desktop;
        session
            .wireless
            .desktop_tracks
            .push(NegotiatedDesktopTrack {
                track_id: "trk_1".to_owned(),
                display_id: "123456789".to_owned(),
                is_virtual: false,
                visible_width: 1920,
                visible_height: 1080,
                coded_width: 1920,
                coded_height: 1080,
                frame_rate: 60,
                bitrate_kbps: 15_000,
                pc_feedback_channel: 3,
                hmd_video_channel: Some(3),
            });
    }
    core.sync_host_input_capture_config();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(cap_log.lock().unwrap().edge_push_armed);

    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!core.effective_desktop_paint_cursors());
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    core.handle_auth_ch1(AuthCh1Event::StopDisplayStreamingRequest(
        pico_protocol::messages::StopDisplayStreamingRequest {
            request_id: "stop_1".to_owned(),
            reason_or_flag: 0,
            display_id: "123456789".to_owned(),
        },
    ));
    pump_capture_events(&mut core, &sink_rx, Duration::from_millis(200)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let sent = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        sent.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev))
                if *ev == InputDeviceEvent::keyboard_reset()
        )),
        "stopping last desktop stream during PCH must send keyboard_reset(); got {sent:?}"
    );
    assert!(
        sent.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
                active: false,
                cursor_screen_object_id,
                ..
            })) if *cursor_screen_object_id == 123456789
        )),
        "stopping last desktop stream during PCH must send PCHRequestEvent(active=false, screen_id!=0); got {sent:?}"
    );
    assert!(
        sent.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)) if *ev == held_btn
        )) && sent.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev)) if *ev == held_key
        )),
        "stopping last desktop stream during PCH must drain held buttons/keys before reset; got {sent:?}"
    );
    assert!(core.effective_desktop_paint_cursors());
    assert!(!cap_log.lock().unwrap().edge_push_armed);
    assert!(!cap_log.lock().unwrap().active);

    if let ConnectionSlot::Authorized { session, .. } = &mut core.connection {
        session.virtual_displays.push(VirtualDisplayDesc {
            display_id: "234567890".to_owned(),
            width: 1920,
            height: 1080,
            frame_rate: 60,
            position_x: 1920,
            position_y: 0,
            rotation: 0,
        });
        session.mark_display_streaming_started(&["234567890".to_owned()]);
        session.wireless.active_mode = ActiveStreamingMode::Desktop;
        session
            .wireless
            .desktop_tracks
            .push(NegotiatedDesktopTrack {
                track_id: "trk_v".to_owned(),
                display_id: "234567890".to_owned(),
                is_virtual: true,
                visible_width: 1920,
                visible_height: 1080,
                coded_width: 1920,
                coded_height: 1080,
                frame_rate: 60,
                bitrate_kbps: 15_000,
                pc_feedback_channel: 3,
                hmd_video_channel: Some(3),
            });
        session.pch.exit_cooldown_until = None;
    }
    core.sync_host_input_capture_config();
    tokio::time::sleep(Duration::from_millis(30)).await;
    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    core.handle_auth_ch1(AuthCh1Event::CloseDisplayRequest(CloseDisplayRequest {
        request_id: "close_v".to_owned(),
        display_id: vec!["234567890".to_owned()],
    }));
    pump_capture_events(&mut core, &sink_rx, Duration::from_millis(200)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let sent_close = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        sent_close.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev))
                if *ev == InputDeviceEvent::keyboard_reset()
        )),
        "closing last desktop display during PCH must send keyboard_reset(); got {sent_close:?}"
    );
    assert!(
        sent_close.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
                active: false,
                cursor_screen_object_id,
                ..
            })) if *cursor_screen_object_id != 0
        )),
        "closing last desktop display during PCH must send PCHRequestEvent(active=false, screen_id!=0); got {sent_close:?}"
    );
    assert!(core.effective_desktop_paint_cursors());
    assert!(!cap_log.lock().unwrap().edge_push_armed);
    assert!(!cap_log.lock().unwrap().active);
}

#[tokio::test(flavor = "current_thread")]
async fn pch_exit_notifies_headset_on_policy_disable_and_vr_stereo_for_active_and_handshaking() {
    let _gpu_guard = DAEMON_CORE_GPU_LOCK.lock().await;
    let PchTestHarness {
        mut core,
        mut out_rx,
        cap_log,
        sink_rx,
        ..
    } = setup_authorized_core_for_pch_test("pch-policy-vr-exit", true, None, None);
    pump_capture_events(&mut core, &sink_rx, Duration::from_secs(2)).await;
    assert!(!core.is_pch_control_engaged());
    assert!(!cap_log.lock().unwrap().active);
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    wait_mock_capture_cond(&cap_log, |g| g.active).await;
    assert!(core.is_pch_control_engaged());
    assert!(cap_log.lock().unwrap().active);
    let echoed = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(echoed.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent { active: true, .. }))
    )));

    core.execute_control_command(
        None,
        ControlCommand::UpdateConnectPolicy {
            confirm_wireless_connect: false,
            auto_connect: false,
            auto_km_reverse_control: false,
        },
    )
    .unwrap();
    pump_capture_events(&mut core, &sink_rx, Duration::from_millis(200)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let sent1 = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(sent1.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev))
            if *ev == InputDeviceEvent::keyboard_reset()
    )));
    assert!(sent1.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
            active: false,
            ..
        }))
    )));
    assert!(!cap_log.lock().unwrap().active);

    core.config_store.connect_policy.auto_km_reverse_control = true;
    if let Some(session) = core.authorized_session_mut() {
        session.pch.requested_by_pc = true;
        session.pch.host_input_capture_active = false;
    }
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    core.execute_control_command(
        None,
        ControlCommand::UpdateConnectPolicy {
            confirm_wireless_connect: false,
            auto_connect: false,
            auto_km_reverse_control: false,
        },
    )
    .unwrap();
    let sent2 = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        sent2.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev))
                if *ev == InputDeviceEvent::keyboard_reset()
        )),
        "disabling auto_km during handshake must immediately emit keyboard_reset(); got {sent2:?}"
    );
    assert!(
        sent2.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
                active: false,
                ..
            }))
        )),
        "disabling auto_km during handshake must immediately emit PCHRequestEvent(active=false); got {sent2:?}"
    );
    assert!(
        core.authorized_session()
            .unwrap()
            .pch
            .pending_deactivate_notify
            .is_none()
    );

    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(cap_log.lock().unwrap().active);
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    core.handle_auth_ch1(AuthCh1Event::LaunchSteamVrRequest(
        pico_protocol::messages::LaunchSteamVrRequest {
            request_id: "vr_launch_1".to_owned(),
        },
    ));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        pico_protocol::messages::StartSteamVrStreamingRequest {
            request_id: "vr_1".to_owned(),
        },
    ));
    pump_capture_events(&mut core, &sink_rx, Duration::from_millis(200)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let sent3 = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        sent3.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev))
                if *ev == InputDeviceEvent::keyboard_reset()
        )),
        "entering VrStereo while PCH active must send keyboard_reset(); got {sent3:?}"
    );
    assert!(
        sent3.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
                active: false,
                ..
            }))
        )),
        "entering VrStereo while PCH active must send PCHRequestEvent(active=false); got {sent3:?}"
    );
    assert!(!cap_log.lock().unwrap().active);
    assert!(!cap_log.lock().unwrap().edge_push_armed);

    core.exit_vr_streaming_to_desktop().unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    if let Some(session) = core.authorized_session_mut() {
        session.pch.requested_by_pc = true;
        session.pch.host_input_capture_active = false;
    }

    core.handle_auth_ch1(AuthCh1Event::LaunchSteamVrRequest(
        pico_protocol::messages::LaunchSteamVrRequest {
            request_id: "vr_launch_2".to_owned(),
        },
    ));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        pico_protocol::messages::StartSteamVrStreamingRequest {
            request_id: "vr_2".to_owned(),
        },
    ));
    let sent4 = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(
        sent4.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(ev))
                if *ev == InputDeviceEvent::keyboard_reset()
        )),
        "entering VrStereo during handshake must immediately send keyboard_reset(); got {sent4:?}"
    );
    assert!(
        sent4.iter().any(|e| matches!(
            e,
            Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent {
                active: false,
                ..
            }))
        )),
        "entering VrStereo during handshake must immediately send PCHRequestEvent(active=false); got {sent4:?}"
    );
    assert!(
        core.authorized_session()
            .unwrap()
            .pch
            .pending_deactivate_notify
            .is_none()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn edge_push_armed_only_during_desktop_streaming_state_a_and_disarmed_in_vr_or_idle() {
    let _gpu_guard = DAEMON_CORE_GPU_LOCK.lock().await;
    let PchTestHarness {
        mut core,
        mut out_rx,
        cap_log,
        sink_rx,
        ..
    } = setup_authorized_core_for_pch_test("pch-edge-arm", false, None, None);
    pump_capture_events(&mut core, &sink_rx, Duration::from_secs(2)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !cap_log.lock().unwrap().edge_push_armed,
        "Idle without desktop streaming must keep edge push disarmed"
    );

    if let Some(session) = core.authorized_session_mut() {
        session.wireless.active_mode = ActiveStreamingMode::Desktop;
    }
    core.sync_host_input_capture_config();
    wait_mock_capture_cond(&cap_log, |g| g.edge_push_armed).await;
    assert!(
        cap_log.lock().unwrap().edge_push_armed,
        "Desktop streaming in State A must arm passive outer-edge push"
    );

    core.handle_auth_ch1(AuthCh1Event::LaunchSteamVrRequest(
        pico_protocol::messages::LaunchSteamVrRequest {
            request_id: "vr_launch_enter_1".to_owned(),
        },
    ));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        pico_protocol::messages::StartSteamVrStreamingRequest {
            request_id: "vr_enter_1".to_owned(),
        },
    ));
    wait_mock_capture_cond(&cap_log, |g| !g.edge_push_armed).await;
    assert!(!cap_log.lock().unwrap().edge_push_armed);

    let _ = core.exit_vr_streaming_to_desktop();
    let tr_req_id = drain_outbound_ch1_envelopes(&mut out_rx)
        .into_iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::Transition.as_i32() =>
            {
                Some(r.request_id)
            }
            _ => None,
        })
        .expect("Transition request_id");
    core.handle_auth_ch1(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
        SetStreamingSessionParamResponse {
            request_id: tr_req_id,
            action_type: SessionActionType::Transition.as_i32(),
            session_param: None,
        },
    )));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!cap_log.lock().unwrap().edge_push_armed);
}

#[tokio::test(flavor = "current_thread")]
async fn session_disconnect_paths_with_auto_km_and_active_pch_never_emit_pch_exit_or_leave_armed() {
    for (idx, mode) in [
        "teardown_closed_transport",
        "disconnect_request",
        "trigger_user_disconnect",
        "attach_new_transport",
    ]
    .iter()
    .enumerate()
    {
        let PchTestHarness {
            mut core,
            mut out_rx,
            cap_log,
            sink_rx,
            ..
        } = setup_authorized_core_for_pch_test(&format!("pch-disc-{idx}"), true, None, None);
        pump_capture_events(&mut core, &sink_rx, Duration::from_secs(2)).await;
        assert!(!cap_log.lock().unwrap().active);
        core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
            active: true,
            show_cursor: false,
        }));
        wait_mock_capture_cond(&cap_log, |g| g.active).await;
        assert!(cap_log.lock().unwrap().active);
        let _ = drain_outbound_ch1_envelopes(&mut out_rx);
        cap_log.lock().unwrap().edge_push_history.clear();

        let conn_id = core.connection.conn_id().unwrap();
        match *mode {
            "teardown_closed_transport" => {
                core.teardown_closed_transport(conn_id, "eof");
            }
            "disconnect_request" => {
                core.handle_pre_auth_ch1(
                    conn_id,
                    PreAuthCh1Event::DisconnectRequest(Box::new(
                        pico_protocol::messages::DisconnectFromPeerDeviceRequest {
                            hmd_device_info: None,
                            external_device_info: None,
                            connection_type: ConnectionType::Tcp.as_i32(),
                            reason: None,
                        },
                    )),
                );
            }
            "trigger_user_disconnect" => {
                core.trigger_user_disconnect().unwrap();
            }
            "attach_new_transport" => {
                let next_conn = core.allocate_conn_id();
                let (next_transport, _next_rx) = ActiveTransportHandle::mock_for_test(next_conn);
                core.attach_new_transport(next_transport);
            }
            _ => unreachable!(),
        }
        pump_capture_events(&mut core, &sink_rx, Duration::from_millis(80)).await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        let sent = drain_outbound_ch1_envelopes(&mut out_rx);
        assert!(
            !sent.iter().any(|e| matches!(
                e,
                Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(_))
                    | Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(_))
            )),
            "disconnect path `{mode}` must NEVER emit PCHRequestEvent or PCH InputDeviceEvent to exiting session; got {sent:?}"
        );
        let g = cap_log.lock().unwrap();
        assert!(
            !g.edge_push_armed && !g.active,
            "disconnect path `{mode}` must leave capture disarmed & inactive; armed={} active={} history={:?}",
            g.edge_push_armed,
            g.active,
            g.edge_push_history
        );
        assert!(
            !g.edge_push_history.contains(&true),
            "disconnect path `{mode}` must never transiently re-arm edge push during teardown; history={:?}",
            g.edge_push_history
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pch_state_b_passes_through_90hz_desktop_reflection_without_exiting_pch() {
    let PchTestHarness {
        mut core,
        mut out_rx,
        cap_log,
        sink_rx,
        desktop_ops,
    } = setup_authorized_core_for_pch_test("pch-s09-reflection", false, None, None);
    pump_capture_events(&mut core, &sink_rx, Duration::from_secs(2)).await;

    core.handle_auth_ch1(AuthCh1Event::PchActive(PchActiveEvent {
        active: true,
        show_cursor: false,
    }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(core.is_pch_control_engaged());
    assert!(!core.effective_desktop_paint_cursors());
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    desktop_ops.lock().unwrap().clear();

    core.handle_auth_ch1(AuthCh1Event::XrShellInputButton(
        pico_protocol::messages::XrShellInputButtonEvent {
            sample_time_ms: 100,
            source_type: 99,
            button_id: 0,
            active: true,
        },
    ));
    core.handle_auth_ch1(AuthCh1Event::Motion(pico_protocol::messages::MotionEvent {
        hmd_timestamp_ms: 105,
        display_id: "123456789".to_owned(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_HOVER_ENTER,
        norm_x: 0.4,
        norm_y: 0.5,
        axis_type: 0,
        axis_value: 0,
    }));
    core.handle_auth_ch1(AuthCh1Event::Motion(pico_protocol::messages::MotionEvent {
        hmd_timestamp_ms: 116,
        display_id: "123456789".to_owned(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_HOVER_MOVE,
        norm_x: 0.45,
        norm_y: 0.55,
        axis_type: 0,
        axis_value: 0,
    }));
    core.handle_auth_ch1(AuthCh1Event::InputDevice(InputDeviceEvent::mouse_button(
        pico_protocol::input::MOUSE_BTN_LEFT,
        true,
    )));
    core.handle_auth_ch1(AuthCh1Event::Motion(pico_protocol::messages::MotionEvent {
        hmd_timestamp_ms: 127,
        display_id: "123456789".to_owned(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_MOVE,
        norm_x: 0.5,
        norm_y: 0.6,
        axis_type: 0,
        axis_value: 0,
    }));
    core.handle_auth_ch1(AuthCh1Event::Motion(pico_protocol::messages::MotionEvent {
        hmd_timestamp_ms: 140,
        display_id: "123456789".to_owned(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_HOVER_EXIT,
        norm_x: 0.5,
        norm_y: 0.6,
        axis_type: 0,
        axis_value: 0,
    }));
    core.handle_auth_ch1(AuthCh1Event::XrShellInputButton(
        pico_protocol::messages::XrShellInputButtonEvent {
            sample_time_ms: 141,
            source_type: 99,
            button_id: 0,
            active: false,
        },
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(
        core.is_pch_control_engaged(),
        "entering/moving/clicking/exiting 3D desktop windows MUST NEVER exit PCH State B"
    );
    assert!(cap_log.lock().unwrap().active);
    assert!(!core.is_pch_in_desktop_window());
    assert!(
        drain_outbound_ch1_envelopes(&mut out_rx).is_empty(),
        "0 PCH mode switches or PCHRequestEvent exits allowed while traversing 3D desktop windows"
    );
    let ops = desktop_ops.lock().unwrap();
    assert!(
        ops.contains(&RecordedTestDesktopOp::Button(
            pico_protocol::input::evdev::BTN_LEFT,
            true
        )),
        "reflected left click must reach DesktopInputInjector; ops={ops:?}"
    );
    assert!(
        ops.contains(&RecordedTestDesktopOp::ReleaseAll),
        "HOVER_EXIT / XrShellInputButton(99, false) must release local reflected drag presses; ops={ops:?}"
    );
}
