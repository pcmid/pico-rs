use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use pico_agent::audio::{AudioBridge, AudioIoBackend};
use pico_agent::capabilities::{PhysicalDisplayInfo, PhysicalDisplayMode};
use pico_agent::channel_table::MediaChannelRole;
use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
use pico_agent::daemon_core::{DaemonCore, HostConfigStore};
use pico_agent::gui_ipc::DiagnosticLogRing;
use pico_agent::logging::{
    DiagnosticForwardLayer, TerminalEnvFilter, register_diagnostic_log_sink,
};
use pico_agent::protocol_session::TransportInboundEvent;
use pico_agent::tray::TrayMenuSnapshot;
use pico_agent::video_encoder::VideoCodecProfile;
use pico_agent::wireless_stream::{
    VrEncodeScalingMode, VrStereoEncodeConfig, WirelessStreamTelemetryUpdate,
};
use pico_ipc::control::{
    ActiveStreamingMode, AuthorizedSessionView, ConnectionStateView, ControlCommand,
    DaemonStateView, DiagnosticLogLevel, HostCapabilities, PendingConfirmView, StreamingSettings,
    UiLanguagePreference, UiLocale, VideoAndMemoryCapabilities, VideoCodecCapability,
    VideoEncoderBackendKind, VrCodecPreference, contains_cjk,
};
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch0::SWITCH_NAME_PICO_CONNECT;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, encode_ch1_event};
use pico_protocol::config::AudioOutputMode as ProtocolAudioOutputMode;
use pico_protocol::frame::MuxFrame;
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ChangeConfigEvent, CloseDisplayRequest, DisplayResolution,
    DisplayStreamingParam, SetDisplayResolutionRequest, StartDisplayStreamingRequest,
};
use tracing::Level;
use tracing::metadata::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Layer as _, SubscriberExt as _};

#[path = "common/in_memory_vdisp.rs"]
mod in_memory_vdisp;

#[derive(Clone, Default)]
struct SharedBufWriter {
    buf: Arc<Mutex<Vec<u8>>>,
}

impl SharedBufWriter {
    fn take_string(&self) -> String {
        let mut guard = self.buf.lock().unwrap();
        let out = String::from_utf8_lossy(&guard).into_owned();
        guard.clear();
        out
    }
}

struct BufGuard(Arc<Mutex<Vec<u8>>>);

impl Write for BufGuard {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for SharedBufWriter {
    type Writer = BufGuard;

    fn make_writer(&'a self) -> Self::Writer {
        BufGuard(Arc::clone(&self.buf))
    }
}

#[derive(Debug, Default)]
struct RecordingAudioBackend;

impl AudioIoBackend for RecordingAudioBackend {
    fn is_available(&self) -> bool {
        true
    }

    fn stop_streams(&mut self) {}
}

#[test]
fn terminal_env_filter_parses_default_overrides_prefixes_and_malformed_fragments() {
    // Unset / empty defaults to INFO
    let default_f = TerminalEnvFilter::parse(None);
    assert_eq!(default_f.default_level(), LevelFilter::INFO);
    assert!(default_f.allows("pico_agent::daemon_core", Level::ERROR));
    assert!(default_f.allows("pico_agent::daemon_core", Level::WARN));
    assert!(default_f.allows("pico_agent::daemon_core", Level::INFO));
    assert!(!default_f.allows("pico_agent::daemon_core", Level::DEBUG));
    assert!(!default_f.allows("pico_agent::daemon_core", Level::TRACE));
    assert_eq!(TerminalEnvFilter::parse(Some("   ")), default_f);

    // Global level overrides
    let dbg = TerminalEnvFilter::parse(Some("debug"));
    assert_eq!(dbg.default_level(), LevelFilter::DEBUG);
    assert!(dbg.allows("any::target", Level::DEBUG));
    assert!(!dbg.allows("any::target", Level::TRACE));

    let off = TerminalEnvFilter::parse(Some("OFF"));
    assert_eq!(off.default_level(), LevelFilter::OFF);
    assert!(!off.allows("any::target", Level::ERROR));

    // Comma-separated global + target prefix matching (longest `::` prefix wins)
    let multi =
        TerminalEnvFilter::parse(Some("warn,pico_agent=debug,pico_agent::daemon_core=trace"));
    assert_eq!(multi.default_level(), LevelFilter::WARN);
    assert!(!multi.allows("other_crate::mod", Level::INFO));
    assert!(multi.allows("other_crate::mod", Level::WARN));
    assert!(multi.allows("pico_agent::net", Level::DEBUG));
    assert!(!multi.allows("pico_agent::net", Level::TRACE));
    // Must not falsely match a sibling crate sharing string prefix without `::`
    assert!(!multi.allows("pico_agent_other::net", Level::INFO));
    assert!(multi.allows("pico_agent::daemon_core", Level::TRACE));
    assert!(multi.allows("pico_agent::daemon_core::sub", Level::TRACE));

    // Malformed directives are ignored gracefully while preserving valid directives and INFO default
    let malformed =
        TerminalEnvFilter::parse(Some("not_a_level,bad=level,=trace,pico_agent::tray=debug"));
    assert_eq!(malformed.default_level(), LevelFilter::INFO);
    assert!(malformed.allows("pico_agent::tray", Level::DEBUG));
    assert!(!malformed.allows("other", Level::DEBUG));

    let all_invalid = TerminalEnvFilter::parse(Some("garbage,foo=bar"));
    assert_eq!(all_invalid.default_level(), LevelFilter::INFO);
}

#[test]
fn dual_layer_terminal_info_filter_preserves_diagnostic_forward_trace_and_daemon_warn_trace_split()
{
    let terminal_buf = SharedBufWriter::default();
    let (mut diag_rx, _dropped, _bridge_guard) = register_diagnostic_log_sink();

    // Exact production dual-layer stack:
    // - Layer 1: terminal fmt::layer() with per-layer TerminalEnvFilter::parse(None) (default INFO)
    // - Layer 2: unfiltered DiagnosticForwardLayer
    let subscriber = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(terminal_buf.clone())
                .with_filter(TerminalEnvFilter::parse(None)),
        )
        .with(DiagnosticForwardLayer);

    let shm = Arc::new(TrackingShmWriter::create("pico-dual-layer-log-test").unwrap());
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm));
    let conn_id = core.allocate_conn_id();
    core.channel_table
        .register_named_switch_channel(SWITCH_NAME_PICO_CONNECT, 1)
        .unwrap();
    core.replace_connection(ConnectionSlot::Ch1Idle {
        conn_id,
        peer_ip: "192.168.51.88".to_owned(),
        pre_verified: None,
    });

    tracing::subscriber::with_default(subscriber, || {
        tracing::error!(target: "pico_agent::test_dual", "dual-layer error probe");
        tracing::warn!(target: "pico_agent::test_dual", "dual-layer warn probe");
        tracing::info!(target: "pico_agent::test_dual", "dual-layer info probe");
        tracing::debug!(target: "pico_agent::test_dual", "dual-layer debug probe");
        tracing::trace!(target: "pico_agent::test_dual", "dual-layer trace probe");

        // 1) Unauthorized AuthCh1Event -> must split into concise WARN + full payload TRACE
        let unauth_ev = Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ChangeConfigEvent {
            config_json_string: r#"{"game":{"asw":true},"secret_probe":"UNAUTH_SENTINEL"}"#
                .to_owned(),
        }));
        let unauth_frame = MuxFrame {
            channel: 1,
            payload: encode_ch1_event(&unauth_ev),
        };
        core.handle_transport_event(TransportInboundEvent::Frame {
            conn_id,
            frame: unauth_frame,
        });

        // 2) Authorized invalid ChangeConfigEvent JSON -> must split into concise WARN + raw JSON TRACE
        let grant = core.media_gate.grant();
        let session = AuthorizedSession::new(
            "PICO 4 Ultra".to_owned(),
            "192.168.51.88".to_owned(),
            grant,
            Arc::clone(&shm),
        );
        core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

        let bad_cfg_ev = Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ChangeConfigEvent {
            config_json_string: "{INVALID_JSON_SENTINEL".to_owned(),
        }));
        let bad_cfg_frame = MuxFrame {
            channel: 1,
            payload: encode_ch1_event(&bad_cfg_ev),
        };
        core.handle_transport_event(TransportInboundEvent::Frame {
            conn_id,
            frame: bad_cfg_frame,
        });
    });

    // Verify terminal output (default INFO filter):
    let term_out = terminal_buf.take_string();
    assert!(term_out.contains("dual-layer error probe"));
    assert!(term_out.contains("dual-layer warn probe"));
    assert!(term_out.contains("dual-layer info probe"));
    assert!(
        !term_out.contains("dual-layer debug probe"),
        "default INFO terminal filter must suppress debug! logs: {term_out}"
    );
    assert!(
        !term_out.contains("dual-layer trace probe"),
        "default INFO terminal filter must suppress trace! logs: {term_out}"
    );
    assert!(
        term_out.contains("blocked unauthorized AuthCh1Event"),
        "terminal must show concise WARN for unauthorized AuthCh1Event: {term_out}"
    );
    assert!(
        !term_out.contains("UNAUTH_SENTINEL"),
        "terminal INFO filter must NOT print full unauthorized AuthCh1Event TRACE payload: {term_out}"
    );
    assert!(
        term_out.contains("ignoring invalid peer ChangeConfigEvent JSON"),
        "terminal must show concise WARN for invalid ChangeConfigEvent JSON: {term_out}"
    );
    assert!(
        !term_out.contains("{INVALID_JSON_SENTINEL"),
        "terminal INFO filter must NOT print raw invalid JSON TRACE payload: {term_out}"
    );
    assert!(
        !contains_cjk(&term_out),
        "terminal runtime logs must be English without CJK characters: {term_out}"
    );

    // Verify DiagnosticForwardLayer captured ALL levels (including DEBUG and TRACE)
    let mut captured = Vec::new();
    while let Ok(entry) = diag_rx.try_recv() {
        assert!(
            !contains_cjk(&entry.message),
            "forwarded diagnostic log must be English without CJK: {entry:?}"
        );
        captured.push(entry);
    }

    assert!(captured.iter().any(|e| {
        e.level == DiagnosticLogLevel::Debug && e.message.contains("dual-layer debug probe")
    }));
    assert!(captured.iter().any(|e| {
        e.level == DiagnosticLogLevel::Trace && e.message.contains("dual-layer trace probe")
    }));

    // Verify unauthorized AuthCh1Event emitted BOTH WARN summary and TRACE full payload
    assert!(captured.iter().any(|e| {
        e.level == DiagnosticLogLevel::Warn
            && e.message.contains("blocked unauthorized AuthCh1Event")
            && e.message.contains("ChangeConfigEvent")
            && !e.message.contains("UNAUTH_SENTINEL")
    }));
    assert!(captured.iter().any(|e| {
        e.level == DiagnosticLogLevel::Trace
            && e.message.contains("unauthorized AuthCh1Event full payload")
            && e.message.contains("UNAUTH_SENTINEL")
    }));

    // Verify invalid ChangeConfigEvent JSON emitted BOTH WARN summary and TRACE raw JSON
    assert!(captured.iter().any(|e| {
        e.level == DiagnosticLogLevel::Warn
            && e.message
                .contains("ignoring invalid peer ChangeConfigEvent JSON")
            && !e.message.contains("{INVALID_JSON_SENTINEL")
    }));
    assert!(captured.iter().any(|e| {
        e.level == DiagnosticLogLevel::Trace
            && e.message
                .contains("invalid peer ChangeConfigEvent raw JSON payload")
            && e.message.contains("{INVALID_JSON_SENTINEL")
    }));

    // Verify dynamic client ring filtering: Trace receives debug+trace, Warn receives only warn+error
    let mut ring = DiagnosticLogRing::new(256, DiagnosticLogLevel::Trace);
    for entry in &captured {
        ring.push(entry.clone());
    }
    let (_dropped_t, batch_trace) = ring.drain_batch(256).unwrap();
    assert!(
        batch_trace
            .iter()
            .any(|e| e.level == DiagnosticLogLevel::Debug)
    );
    assert!(
        batch_trace
            .iter()
            .any(|e| e.level == DiagnosticLogLevel::Trace)
    );

    ring.set_min_level(DiagnosticLogLevel::Warn);
    for entry in &captured {
        ring.push(entry.clone());
    }
    let (_dropped_w, batch_warn) = ring.drain_batch(256).unwrap();
    assert!(!batch_warn.is_empty());
    assert!(batch_warn.iter().all(|e| matches!(
        e.level,
        DiagnosticLogLevel::Warn | DiagnosticLogLevel::Error
    )));
}

#[test]
fn tray_bilingual_snapshots_and_set_ui_language_command_persistence() {
    let states = vec![
        DaemonStateView {
            connection_state: ConnectionStateView::Disconnected,
            manual_detect_endpoint: None,
            ..DaemonStateView::default()
        },
        DaemonStateView {
            connection_state: ConnectionStateView::HandshakingCh0,
            manual_detect_endpoint: Some("192.168.50.16:29345".to_owned()),
            ..DaemonStateView::default()
        },
        DaemonStateView {
            connection_state: ConnectionStateView::Ch1Idle,
            manual_detect_endpoint: Some("192.168.50.16:29345".to_owned()),
            ..DaemonStateView::default()
        },
        DaemonStateView {
            connection_state: ConnectionStateView::AwaitingWirelessConfirm(PendingConfirmView {
                request_token: 42,
                hmd_name: "PICO 4 Ultra".to_owned(),
                peer_ip: "192.168.51.20".to_owned(),
                remaining_ms: 24_500,
            }),
            disconnect_enabled: true,
            manual_detect_endpoint: Some("192.168.50.16:29345".to_owned()),
            ..DaemonStateView::default()
        },
        DaemonStateView {
            connection_state: ConnectionStateView::Authorized(AuthorizedSessionView {
                hmd_name: "PICO Space Pro".to_owned(),
                peer_ip: "192.168.51.20".to_owned(),
                hmd_battery_percent: Some(90),
                left_controller_battery_percent: Some(80),
                right_controller_battery_percent: Some(75),
                is_dp_vr: false,
            }),
            disconnect_enabled: true,
            manual_detect_endpoint: Some("192.168.50.16:29345".to_owned()),
            ..DaemonStateView::default()
        },
    ];

    for state in &states {
        let zh = TrayMenuSnapshot::from_state_with_locale(state, UiLocale::ZhCn);
        let en = TrayMenuSnapshot::from_state_with_locale(state, UiLocale::En);
        assert_eq!(zh.locale, UiLocale::ZhCn);
        assert_eq!(en.locale, UiLocale::En);

        for s in [&zh.title, &zh.tooltip, &zh.status_label, &zh.endpoint_label] {
            assert!(!s.trim().is_empty(), "ZhCn tray string must be non-empty");
        }
        assert!(!zh.items.is_empty());
        for item in &zh.items {
            assert!(
                !item.label.trim().is_empty(),
                "ZhCn tray item label must be non-empty"
            );
        }
        for s in [&en.title, &en.tooltip, &en.status_label, &en.endpoint_label] {
            assert!(!s.trim().is_empty(), "En tray string must be non-empty");
            assert!(
                !contains_cjk(s),
                "En tray string must not contain CJK characters: {s}"
            );
        }
        assert!(!en.items.is_empty());
        for item in &en.items {
            assert!(
                !item.label.trim().is_empty(),
                "En tray item label must be non-empty"
            );
            assert!(
                !contains_cjk(&item.label),
                "En tray item label must not contain CJK characters: {}",
                item.label
            );
        }
    }

    // Test SetUiLanguage IPC command updates DaemonStateView, refreshes TrayController, and persists
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("agent_config.json");
    // Legacy config without ui_language must load cleanly with Auto default
    std::fs::write(
        &cfg_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "streaming": StreamingSettings::default(),
            "connect_policy": pico_protocol::config::HostConnectPolicy::default(),
        }))
        .unwrap(),
    )
    .unwrap();
    let loaded_legacy = HostConfigStore::load_or_default(cfg_path.clone()).unwrap();
    assert_eq!(loaded_legacy.ui_language, UiLanguagePreference::Auto);

    let shm = Arc::new(TrackingShmWriter::create("pico-tray-lang-ipc-test").unwrap());
    let (mut core, _rx) = DaemonCore::new(Arc::clone(&shm));
    core.config_store = loaded_legacy;

    core.execute_control_command(
        None,
        ControlCommand::SetUiLanguage(UiLanguagePreference::En),
    )
    .unwrap();
    assert_eq!(
        core.build_current_state_view().ui_language,
        UiLanguagePreference::En
    );
    assert_eq!(core.tray_controller.current_snapshot().locale, UiLocale::En);
    assert!(!contains_cjk(
        &core.tray_controller.current_snapshot().status_label
    ));

    let reloaded = HostConfigStore::load_or_default(cfg_path).unwrap();
    assert_eq!(reloaded.ui_language, UiLanguagePreference::En);
}

#[test]
fn multi_display_desktop_displays_telemetry_vr_default_avc_and_headset_mic_isolation() {
    let shm = Arc::new(TrackingShmWriter::create("pico-multidisp-avc-mic-test").unwrap());
    let (mut core, _rx) = DaemonCore::new(Arc::clone(&shm));

    // 1) Verify VR default H.264 / AVC alignment across StreamingSettings, VrStereoEncodeConfig & DaemonCore
    let default_settings = StreamingSettings::default();
    assert_eq!(default_settings.game_codec, VrCodecPreference::Avc);
    assert_eq!(
        VrStereoEncodeConfig::default().preferred_codec,
        VideoCodecProfile::H264
    );
    assert_eq!(
        VrStereoEncodeConfig::from_streaming_settings(
            &default_settings,
            VrEncodeScalingMode::LinearDirect,
            90
        )
        .preferred_codec,
        VideoCodecProfile::H264
    );
    assert_eq!(
        core.current_vr_encode_config().preferred_codec,
        VideoCodecProfile::H264
    );

    // 2) Verify headset mic inbound isolation & audio_mic_enabled gating
    let backend = RecordingAudioBackend;
    core.audio_bridge = AudioBridge::new(Box::new(backend), Arc::clone(&core.media_gate));

    let conn_id = core.allocate_conn_id();
    core.channel_table
        .register_named_switch_channel(SWITCH_NAME_PICO_CONNECT, 1)
        .unwrap();
    core.set_host_capabilities(HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    });
    let phys = PhysicalDisplayInfo {
        display_id: "phys_hdmi_1".to_owned(),
        connector_name: "HDMI-A-1".to_owned(),
        display_name: "HDMI-A-1".to_owned(),
        native_width: 2560,
        native_height: 1440,
        logical_width: 2560,
        logical_height: 1440,
        stream_width: 2560,
        stream_height: 1440,
        refresh_hz: 60,
        origin_x: 0,
        origin_y: 0,
        rotation_clockwise_degree: 0,
        main_display: true,
        modes: vec![PhysicalDisplayMode {
            width: 2560,
            height: 1440,
            refresh_hz: 60,
        }],
    };
    let grant = core.media_gate.grant();
    let session = AuthorizedSession::new(
        "PICO 4 Ultra".to_owned(),
        "192.168.51.30".to_owned(),
        grant,
        Arc::clone(&shm),
    )
    .with_physical_displays(vec![phys]);
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });
    core.audio_bridge
        .update_policy(ProtocolAudioOutputMode::Both, true);

    // Bind headset mic inbound on channel 3 and verify inbound PCM routes to headset_mic_ring, NEVER playback
    core.channel_table
        .bind_authorized_media_channel(3, MediaChannelRole::HeadsetMicInbound)
        .unwrap();
    let pcm_frame = vec![0x11, 0x22, 0x33, 0x44];
    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id,
        frame: MuxFrame {
            channel: 3,
            payload: pcm_frame.clone().into(),
        },
    });
    assert_eq!(core.audio_bridge.stats().headset_mic_allowed_frames, 1);
    assert_eq!(core.audio_bridge.drain_headset_mic_pcm(64), pcm_frame);

    // Disable audio_mic_enabled via UpdateStreamingSettings -> headset mic PCM must be blocked
    let mic_off_settings = StreamingSettings {
        audio_mic_enabled: false,
        ..StreamingSettings::default()
    };
    core.execute_control_command(
        None,
        ControlCommand::UpdateStreamingSettings(mic_off_settings),
    )
    .unwrap();
    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id,
        frame: MuxFrame {
            channel: 3,
            payload: pcm_frame.into(),
        },
    });
    assert_eq!(
        core.audio_bridge.stats().headset_mic_allowed_frames,
        1,
        "disabling audio_mic_enabled must block subsequent headset mic frames"
    );
    assert_eq!(core.audio_bridge.stats().headset_mic_blocked_policy, 1);

    // 3) Multi-display desktop streaming: 1 physical + 2 virtual displays -> desktop_displays tracks all 3
    core.set_virtual_display_provider(Some(Arc::new(
        in_memory_vdisp::InMemoryVirtualOutputProvider::new(),
    )));
    let send_ch1 = |core: &mut DaemonCore, ev: AuthCh1Event| {
        let frame = MuxFrame {
            channel: 1,
            payload: encode_ch1_event(&Ch1EventEnvelope::Auth(ev)),
        };
        core.handle_transport_event(TransportInboundEvent::Frame { conn_id, frame });
    };

    for req_id in ["add-vd-0", "add-vd-1"] {
        send_ch1(
            &mut core,
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: req_id.to_owned(),
                frame_rate: 72,
            }),
        );
    }

    let vdisp_ids: Vec<String> = match &core.connection {
        ConnectionSlot::Authorized { session, .. } => session
            .virtual_displays
            .iter()
            .map(|d| d.display_id.clone())
            .collect(),
        _ => panic!("expected Authorized"),
    };
    assert_eq!(vdisp_ids.len(), 2);

    send_ch1(
        &mut core,
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "start-3-disp".to_owned(),
            streaming_params: vec![
                DisplayStreamingParam {
                    display_id: "phys_hdmi_1".to_owned(),
                    resolution: Some(DisplayResolution {
                        width: 2560.0,
                        height: 1440.0,
                        scale: 1.0,
                    }),
                    frame_rate: 60,
                    bitrate_kbps: 20_000,
                    ..Default::default()
                },
                DisplayStreamingParam {
                    display_id: vdisp_ids[0].clone(),
                    resolution: Some(DisplayResolution {
                        width: 1920.0,
                        height: 1080.0,
                        scale: 1.0,
                    }),
                    frame_rate: 72,
                    bitrate_kbps: 15_000,
                    ..Default::default()
                },
                DisplayStreamingParam {
                    display_id: vdisp_ids[1].clone(),
                    resolution: Some(DisplayResolution {
                        width: 1600.0,
                        height: 900.0,
                        scale: 1.0,
                    }),
                    frame_rate: 90,
                    bitrate_kbps: 12_000,
                    ..Default::default()
                },
            ],
        }),
    );

    // Feed live per-display telemetry for all 3 tracks
    for (did, w, h, fps) in [
        ("phys_hdmi_1", 2560, 1440, 59.8),
        (vdisp_ids[0].as_str(), 1920, 1080, 71.9),
        (vdisp_ids[1].as_str(), 1600, 900, 89.6),
    ] {
        core.apply_wireless_stream_telemetry(WirelessStreamTelemetryUpdate {
            mode: ActiveStreamingMode::Desktop,
            display_id: Some(did.to_owned()),
            encoder_backend: "Vulkan Video".to_owned(),
            codec_name: "HEVC".to_owned(),
            visible_width: w,
            visible_height: h,
            coded_width: w,
            coded_height: h,
            active_video_tracks: 3,
            push_fps: fps,
            push_bitrate_kbps: 15_000,
            target_bitrate_kbps: 20_000,
            pushed_frame_count: 10,
        });
    }

    let snap3 = core.build_current_state_view();
    assert_eq!(snap3.streaming_telemetry.mode, ActiveStreamingMode::Desktop);
    assert_eq!(snap3.streaming_telemetry.desktop_displays.len(), 3);
    assert_eq!(
        snap3.streaming_telemetry.desktop_displays[0].display_name,
        "HDMI-A-1"
    );
    assert_eq!(snap3.streaming_telemetry.desktop_displays[0].width, 2560);
    assert_eq!(snap3.streaming_telemetry.desktop_displays[0].height, 1440);
    assert_eq!(snap3.streaming_telemetry.desktop_displays[0].fps, 60);
    assert_eq!(
        snap3.streaming_telemetry.desktop_displays[1].display_name,
        "PICODisplay0"
    );
    assert_eq!(snap3.streaming_telemetry.desktop_displays[1].fps, 72);
    assert_eq!(
        snap3.streaming_telemetry.desktop_displays[2].display_name,
        "PICODisplay1"
    );
    assert_eq!(snap3.streaming_telemetry.desktop_displays[2].width, 1600);
    assert_eq!(snap3.streaming_telemetry.desktop_displays[2].fps, 90);

    // Resize virtual display 1 -> desktop_displays reflects updated resolution
    send_ch1(
        &mut core,
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "resize-vd-1".to_owned(),
            display_id: vdisp_ids[1].clone(),
            resolution: Some(DisplayResolution {
                width: 2048.0,
                height: 1152.0,
                scale: 1.0,
            }),
        }),
    );
    let snap_resized = core.build_current_state_view();
    assert_eq!(
        snap_resized.streaming_telemetry.desktop_displays[2].width,
        2048
    );
    assert_eq!(
        snap_resized.streaming_telemetry.desktop_displays[2].height,
        1152
    );

    // Close virtual display 0 -> desktop_displays shrinks to 2 and preserves PICODisplay1's name
    send_ch1(
        &mut core,
        AuthCh1Event::CloseDisplayRequest(CloseDisplayRequest {
            request_id: "close-vd-0".to_owned(),
            display_id: vec![vdisp_ids[0].clone()],
        }),
    );
    let snap2 = core.build_current_state_view();
    assert_eq!(snap2.streaming_telemetry.desktop_displays.len(), 2);
    assert_eq!(
        snap2.streaming_telemetry.desktop_displays[0].display_name,
        "HDMI-A-1"
    );
    assert_eq!(
        snap2.streaming_telemetry.desktop_displays[1].display_name,
        "PICODisplay1"
    );
    assert_eq!(snap2.streaming_telemetry.desktop_displays[1].width, 2048);
}
