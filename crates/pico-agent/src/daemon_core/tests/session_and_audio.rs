use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use pico_ipc::control::HostCapabilities;
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::frame::try_decode_mux_frame;
use pico_protocol::messages::{SessionActionType, SetStreamingSessionParamResponse, SteamVrState};
use tokio::net::{TcpListener, TcpStream};

use super::super::*;
use super::harness::{
    DAEMON_CORE_GPU_LOCK, PchTestHarness, SharedTestAudioBackend, drain_outbound_ch1_envelopes,
    setup_authorized_core_for_pch_test, wait_outbound_ch1_envelopes_matching,
};
use crate::connection_slot::{AuthorizedSession, ConnectionSlot};
use crate::protocol_session::{TransportInboundEvent, attach_tcp_stream};

#[tokio::test(flavor = "current_thread")]
async fn set_host_capabilities_bidirectional_vr_readiness_notifies_and_resets_ready_state() {
    use pico_ipc::control::{
        VideoAndMemoryCapabilities, VideoCodecCapability, VideoEncoderBackendKind,
    };

    let PchTestHarness {
        mut core,
        mut out_rx,
        ..
    } = setup_authorized_core_for_pch_test("vr-cap-bidir", false, None, None);
    core.set_host_capabilities(HostCapabilities::default());
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    let vr_caps = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264],
            ..VideoAndMemoryCapabilities::default()
        },
        ..HostCapabilities::default()
    };
    core.set_host_capabilities(vr_caps);
    let up_sent = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(up_sent.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(ev))
            if ev.result.as_ref().is_some_and(|r| r.result_code == 0)
    )));
    assert!(up_sent.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
            if ev.steamvr_state == 1
    )));

    if let Some(session) = core.authorized_session_mut() {
        session.wireless.steamvr_state = SteamVrState::Ready;
    }
    core.set_host_capabilities(HostCapabilities::default());
    assert_eq!(
        core.authorized_session().unwrap().wireless.steamvr_state,
        SteamVrState::Standby
    );
    let down_sent = drain_outbound_ch1_envelopes(&mut out_rx);
    assert!(down_sent.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(ev))
            if ev.result.as_ref().is_some_and(|r| r.result_code == -1)
    )));
    assert!(down_sent.iter().any(|e| matches!(
        e,
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(ev))
            if ev.steamvr_state == 0
    )));
}

#[tokio::test(flavor = "current_thread")]
async fn authorized_session_replacement_auto_cleans_wireless_pch_clipboard_cursor_and_vdisp_state()
{
    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!(
            "pico-session-auto-clean-test-{}",
            std::process::id()
        ))
        .expect("create test tracking shm"),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));
    let captured_tx = Arc::new(std::sync::Mutex::new(None));
    core.audio_bridge = crate::audio::AudioBridge::new(
        Box::new(SharedTestAudioBackend {
            captured_tx: Arc::clone(&captured_tx),
        }),
        Arc::clone(&core.media_gate),
    );
    core.enable_async_clipboard_io();

    let conn_1 = core.allocate_conn_id();
    core.channel_table
        .register_switch_control(1, &[2])
        .expect("register ch1");
    let grant_1 = core.media_gate.grant();
    let mut session_1 = AuthorizedSession::new(
        "HMD-Session-1".to_owned(),
        "192.168.51.21".to_owned(),
        grant_1,
        Arc::clone(&shm_writer),
    );
    session_1.video_streaming_active = true;
    session_1.wireless.active_mode = ActiveStreamingMode::Desktop;
    session_1.wireless.steamvr_state = SteamVrState::Streaming;
    session_1.pch.host_input_capture_active = true;
    session_1.pch.in_desktop_window = true;
    session_1
        .in_flight_vdisp_creates
        .insert("vdisp-a".to_owned());
    session_1
        .in_flight_vdisp_resizes
        .insert("vdisp-b".to_owned());
    let norm_clip = pico_protocol::clipboard::NormalizedClipboard::normalize(
        "text/plain;charset=utf-8",
        "session-1-secret",
        b"session-1-secret",
    )
    .expect("normalize test clipboard");
    session_1
        .pending_remote_clipboard_writes
        .push_back(norm_clip);

    core.replace_connection(ConnectionSlot::Authorized {
        conn_id: conn_1,
        session: session_1,
    });
    assert!(core.is_pch_control_engaged());
    assert!(core.is_pch_in_desktop_window());

    // 替换为 Ch1Idle 后，Session 1 所属无线态、PCH 状态、在途虚拟屏集合与待写远端剪贴板队列必须随枚举销毁自动清空。
    core.replace_connection(ConnectionSlot::Ch1Idle {
        conn_id: conn_1,
        peer_ip: "192.168.51.21".to_owned(),
        pre_verified: None,
    });
    assert!(!core.is_pch_control_engaged());
    assert!(!core.is_pch_in_desktop_window());
    assert!(core.take_pending_remote_clipboard_writes().is_empty());

    let conn_2 = core.allocate_conn_id();
    let grant_2 = core.media_gate.grant();
    let session_2 = AuthorizedSession::new(
        "HMD-Session-2".to_owned(),
        "192.168.51.22".to_owned(),
        grant_2,
        Arc::clone(&shm_writer),
    );
    core.replace_connection(ConnectionSlot::Authorized {
        conn_id: conn_2,
        session: session_2,
    });
    let s2 = core.authorized_session().expect("session 2 active");
    assert_eq!(s2.wireless.active_mode, ActiveStreamingMode::Idle);
    assert_eq!(s2.wireless.steamvr_state, SteamVrState::Standby);
    assert!(s2.in_flight_vdisp_creates.is_empty());
    assert!(s2.in_flight_vdisp_resizes.is_empty());
    assert!(s2.pending_remote_clipboard_writes.is_empty());
    assert!(!core.is_pch_control_engaged());
}

#[tokio::test(flavor = "current_thread")]
async fn direct_downlink_audio_streams_to_media_outbound_without_daemon_core_wakeup() {
    use tokio::io::AsyncReadExt;

    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-direct-audio-test-{}", std::process::id()))
            .expect("create test tracking shm"),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));
    let captured_tx = Arc::new(std::sync::Mutex::new(None));
    core.audio_bridge = crate::audio::AudioBridge::new(
        Box::new(SharedTestAudioBackend {
            captured_tx: Arc::clone(&captured_tx),
        }),
        Arc::clone(&core.media_gate),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (client_res, accept_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
    let mut peer = client_res.unwrap();
    let (server_stream, peer_addr) = accept_res.unwrap();

    let conn_id = core.allocate_conn_id();
    let (in_tx, _in_rx) = mpsc::channel::<TransportInboundEvent>(16);
    let transport = attach_tcp_stream(
        conn_id,
        server_stream,
        peer_addr,
        [0x55; 8],
        false,
        Duration::from_secs(60),
        in_tx,
    );
    core.attach_new_transport(transport);
    core.channel_table
        .register_switch_control(1, &[3])
        .expect("register ch1 and media ch3");

    let grant = core.media_gate.grant();
    let mut session = AuthorizedSession::new(
        "Audio-HMD".to_owned(),
        peer_addr.ip().to_string(),
        grant,
        Arc::clone(&shm_writer),
    );
    session.video_streaming_active = true;
    session.wireless.active_mode = ActiveStreamingMode::Desktop;
    session.wireless.hmd_audio_downlink_channel = Some(3);
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

    // 直接从 PipeWire 模拟采集端向 `pcm_tx` 压入一包 10ms 48kHz PCM（1920 B），全程不调用任何 `DaemonCore` 方法！
    let pw_pcm_tx = captured_tx
        .lock()
        .unwrap()
        .clone()
        .expect("AudioBridge direct task must install pcm_tx");
    pw_pcm_tx.try_send([0x3Au8; 1920]).expect("send 10ms PCM");

    let mut rx_buf = BytesMut::new();
    let mut tmp = [0u8; 4096];
    let audio_mux = loop {
        let n = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut tmp))
            .await
            .expect("peer should receive direct audio frame without DaemonCore wakeup")
            .unwrap();
        assert!(n > 0);
        rx_buf.extend_from_slice(&tmp[..n]);
        let mut found = None;
        while let Some(mux) = try_decode_mux_frame(&mut rx_buf).unwrap() {
            if mux.channel == 3 {
                found = Some(mux);
            }
        }
        if let Some(m) = found {
            break m;
        }
    };
    assert_eq!(audio_mux.payload.len(), 1920);
    assert!(audio_mux.payload.iter().all(|&b| b == 0x3A));

    // 会话断开后，捕获发送端被自动清除，旧 `pw_pcm_tx` 不再外发任何帧。
    core.replace_connection(ConnectionSlot::Disconnected);
    assert!(captured_tx.lock().unwrap().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn stage2_inbound_channels_stay_registered_until_matching_session_param_response() {
    let _gpu_guard = DAEMON_CORE_GPU_LOCK.lock().await;
    // L7：发出 SetStreamingSessionParamRequest(Transition/切流) 后、收到匹配 Response 之前，
    // 旧入站音频/控制通道必须留在 channel_table 放行（零 DropUnregistered），收到 Response 后再解绑旧通道。
    let PchTestHarness {
        mut core,
        mut out_rx,
        ..
    } = setup_authorized_core_for_pch_test("l7-staged-unbind", false, None, None);
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    // 1) 启动 VR 串流并完成协商（绑定音频/控制/反馈入站通道）
    core.handle_auth_ch1(AuthCh1Event::LaunchSteamVrRequest(
        pico_protocol::messages::LaunchSteamVrRequest {
            request_id: "l7_vr_launch".to_owned(),
        },
    ));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);
    core.handle_auth_ch1(AuthCh1Event::StartSteamVrStreamingRequest(
        pico_protocol::messages::StartSteamVrStreamingRequest {
            request_id: "l7_vr_start".to_owned(),
        },
    ));
    let vr_req = drain_outbound_ch1_envelopes(&mut out_rx)
        .into_iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::SteamVr.as_i32() =>
            {
                Some(*r)
            }
            _ => None,
        })
        .expect("must emit SteamVr SetStreamingSessionParamRequest");
    let vr_sp = vr_req.session_param.clone().unwrap();
    let old_ctrl_ch = vr_sp
        .control_track
        .as_ref()
        .and_then(|t| t.transport.as_ref())
        .map(|t| t.channel_id as u8)
        .expect("VR control track channel");
    let old_fb_channels: Vec<u8> = vr_sp
        .video_tracks
        .iter()
        .filter_map(|t| t.transport.as_ref().map(|tp| tp.channel_id as u8))
        .collect();
    assert_eq!(
        old_fb_channels.len(),
        2,
        "VR stereo must bind 2 video feedback channels"
    );
    core.handle_auth_ch1(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
        SetStreamingSessionParamResponse {
            request_id: vr_req.request_id.clone(),
            action_type: SessionActionType::SteamVr.as_i32(),
            session_param: Some(vr_sp),
        },
    )));
    let _ = drain_outbound_ch1_envelopes(&mut out_rx);

    assert!(matches!(
        core.channel_table.classify(old_ctrl_ch),
        crate::channel_table::ChannelRoute::AuthorizedMedia(_)
    ));
    for &fb_ch in &old_fb_channels {
        assert!(matches!(
            core.channel_table.classify(fb_ch),
            crate::channel_table::ChannelRoute::AuthorizedMedia(_)
        ));
    }

    // 2) 发起退出 VR（发出 Transition Request，头显尚未回复 Response）
    core.exit_vr_streaming_to_desktop().unwrap();
    let tr_req =
        wait_outbound_ch1_envelopes_matching(&mut out_rx, Duration::from_secs(2), |envs| {
            envs.iter().any(|e| {
                matches!(
                    e,
                    Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                        if r.action_type == SessionActionType::Transition.as_i32()
                )
            })
        })
        .await
        .into_iter()
        .find_map(|e| match e {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::Transition.as_i32() =>
            {
                Some(*r)
            }
            _ => None,
        })
        .expect("must emit Transition SetStreamingSessionParamRequest");

    // 收到 Response 之前，旧 VR 视频反馈通道仍在并集中保持可路由（防止在途包触发 DropUnregistered）
    for &fb_ch in &old_fb_channels {
        assert!(
            matches!(
                core.channel_table.classify(fb_ch),
                crate::channel_table::ChannelRoute::AuthorizedMedia(_)
            ),
            "old VR video feedback channel {fb_ch} must remain registered until Transition Response arrives"
        );
    }

    // 3) 收到匹配的 Transition Response 后，立即提交目标表并卸载旧 VR 视频反馈通道（基础控制通道保留）
    core.handle_auth_ch1(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
        SetStreamingSessionParamResponse {
            request_id: tr_req.request_id,
            action_type: SessionActionType::Transition.as_i32(),
            session_param: None,
        },
    )));
    for &fb_ch in &old_fb_channels {
        assert!(
            matches!(
                core.channel_table.classify(fb_ch),
                crate::channel_table::ChannelRoute::DropUnregistered
            ),
            "old VR video feedback channel {fb_ch} must be unbound once Transition Response is received"
        );
    }
    assert!(matches!(
        core.channel_table.classify(old_ctrl_ch),
        crate::channel_table::ChannelRoute::AuthorizedMedia(_)
    ));
}
