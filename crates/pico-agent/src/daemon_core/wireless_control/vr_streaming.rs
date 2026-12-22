use std::net::SocketAddr;

use bytes::Bytes;
use pico_ipc::control::{ActiveStreamingMode, StreamingTelemetryView};
use pico_ipc::time::MonotonicNs;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::media::{
    encode_audio_session_config_json, encode_vr_game_session_config_json_with_bit_depth,
};
use pico_protocol::messages::{
    ChangeBodyTrackingStateEvent, ChangeFaceTrackingStateEvent, ChangeHandTrackingStateEvent,
    ConnectionType, DEFAULT_SESSION_NAME, DEFAULT_STREAM_FRAMING_MODE, LaunchSteamVrResponse,
    RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM, RpcResult, SessionActionType, SessionParam,
    SetStreamingSessionParamRequest, SetStreamingSessionParamResponse,
    StartSteamVrStreamingResponse, SteamVrState, StopSteamVrStreamingResponse, StreamFramingParam,
    StreamingDebugOptionsEvent, TrackDirection, TransportParam, UpdateSteamVrAppEvent,
    UpdateSteamVrStateEvent, VR_EYE_TRACK_LEFT, VR_EYE_TRACK_RIGHT, VideoBitDepthKind,
    VideoCodecParam, VideoTrack,
};

use crate::daemon_core::DaemonCore;
use crate::daemon_core::session_state::generate_short_wire_id;
use crate::udp_probe::UdpProbeMode;
use crate::wireless_stream::{
    codec_profile_to_wire_kind, codec_profile_wire_name, resolve_supported_codec_profile_for_host,
};

impl DaemonCore {
    pub(in crate::daemon_core) fn handle_launch_steamvr_request(&mut self, request_id: String) {
        let openxr_owns_vr = self.openxr_registry.active_session_count() > 0
            || self.pending_openxr_session_exit_deadline.is_some();
        let target_state = if let Some(session) = self.authorized_session_mut() {
            if !openxr_owns_vr {
                session.wireless.hmd_launched_vr = true;
            }
            if session.wireless.steamvr_state != SteamVrState::Streaming {
                session.wireless.steamvr_state = SteamVrState::Ready;
            }
            session.wireless.steamvr_state
        } else {
            SteamVrState::Ready
        };
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::LaunchSteamVrResponse(LaunchSteamVrResponse {
                request_id,
                result: Some(RpcResult::success()),
            }),
        ));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(
            UpdateSteamVrStateEvent {
                steamvr_state: target_state.as_i32(),
            },
        )));
    }

    pub(in crate::daemon_core) fn handle_start_steamvr_streaming_request(
        &mut self,
        request_id: String,
    ) {
        let active_openxr_sessions = self.openxr_registry.active_session_count();
        let has_recreate_grace_client = self.pending_openxr_session_exit_deadline.is_some()
            && self.openxr_registry.has_connected_clients();
        let hmd_launched_vr = self
            .authorized_session()
            .is_some_and(|s| s.wireless.hmd_launched_vr);

        if active_openxr_sessions == 0 && !has_recreate_grace_client && !hmd_launched_vr {
            tracing::warn!(
                target: super::LOG_TARGET,
                request_id = %request_id,
                "rejecting StartSteamVrStreamingRequest with 0 active OpenXR sessions and no recreate grace client"
            );
            self.pending_openxr_session_exit_deadline = None;
            if let Some(session) = self.authorized_session_mut() {
                session.wireless.steamvr_state = SteamVrState::Standby;
                session.wireless.hmd_launched_vr = false;
            }
            self.publish_state_snapshot();
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                AuthCh1Event::StartSteamVrStreamingResponse(StartSteamVrStreamingResponse {
                    request_id,
                    result: Some(RpcResult::new(
                        RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM,
                        "No active OpenXR session",
                    )),
                }),
            ));
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(
                UpdateSteamVrStateEvent {
                    steamvr_state: SteamVrState::Standby.as_i32(),
                },
            )));
            return;
        }

        let channels = match self.stage_stage2_inbound_channels(2) {
            Ok(ch) => ch,
            Err(err) => {
                tracing::error!(
                    target: super::LOG_TARGET,
                    ?err,
                    "Stage 2 VR stereo channel allocation failed"
                );
                self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                    AuthCh1Event::StartSteamVrStreamingResponse(StartSteamVrStreamingResponse {
                        request_id,
                        result: Some(RpcResult::new(
                            RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM,
                            format!("Channel allocation failed: {err}"),
                        )),
                    }),
                ));
                return;
            }
        };

        let vr_cfg = self.vr_encode_config;
        let gpu_ctx = self.ensure_default_gpu_context().ok();
        let vk_codecs = &self.host_capabilities.video_and_memory.supported_codecs;
        let resolved_codec = resolve_supported_codec_profile_for_host(
            gpu_ctx.as_deref(),
            vk_codecs,
            vr_cfg.preferred_codec,
        );
        self.vr_resolved_codec = resolved_codec;

        // 仅在存在真实活跃 OpenXR 会话时清除重建宽限计时器；
        // 若正处于 0 活跃会话的 800ms 重建宽限期内（例如 Proton 预检 9ms 销毁会话后尚未断连），
        // 必须保留该计时器，确保后续客户端断连或宽限期到期时自动拆轨退回桌面。
        if active_openxr_sessions > 0 {
            self.pending_openxr_session_exit_deadline = None;
        }
        let negotiated_period_ns = (1_000_000_000_u64 / u64::from(vr_cfg.refresh_rate.max(1)))
            .clamp(1_000_000, 100_000_000);
        self.display_period_ns = negotiated_period_ns as i64;
        let (aligned_offset_ns, rtt_us) = self
            .clock_sync
            .last_measurement()
            .map_or((0, 0), |m| (m.aligned_offset_ns, m.rtt_us));
        self.shm_writer
            .update_link_telemetry(aligned_offset_ns, rtt_us, negotiated_period_ns);

        let udp_probe = self.bind_fresh_udp_probe(UdpProbeMode::VrStereo);
        let (effective_w, effective_h) = vr_cfg.effective_eye_extent();
        let (coded_w, coded_h) = vr_cfg.coded_eye_extent();
        let per_eye_kbps = vr_cfg.per_eye_bitrate_kbps();
        let wire_codec = codec_profile_to_wire_kind(resolved_codec).as_i32();
        let wire_bit_depth = if resolved_codec.is_10bit() {
            VideoBitDepthKind::Bit10.as_i32()
        } else {
            VideoBitDepthKind::Bit8.as_i32()
        };

        let Some((session_id, audio_tracks, control_track, left_track_id, right_track_id)) =
            self.authorized_session_mut().map(|session| {
                session.cursor_style_tracker.reset();
                session.wireless.cancel_draining_vr_workers();
                session.wireless.retire_all_desktop_workers();
                if let Some(worker) = session.wireless.vr_worker.take() {
                    session.wireless.retire_vr_worker(worker);
                }
                session.wireless.last_stream_frame_at = None;
                session.wireless.desktop_tracks.clear();
                session.wireless.pc_vr_left_feedback_channel = channels.video_feedback_channels[0];
                session.wireless.pc_vr_right_feedback_channel = channels.video_feedback_channels[1];
                session.mark_display_streaming_started(&[
                    VR_EYE_TRACK_LEFT.to_owned(),
                    VR_EYE_TRACK_RIGHT.to_owned(),
                ]);
                session.wireless.steamvr_state = SteamVrState::Streaming;
                session.wireless.active_mode = ActiveStreamingMode::VrStereo;
                (
                    session.wireless.session_id.clone(),
                    session.wireless.base_audio_tracks(),
                    session.wireless.base_control_track(),
                    session.wireless.vr_left_track_id.clone(),
                    session.wireless.vr_right_track_id.clone(),
                )
            })
        else {
            return;
        };
        self.collect_retiring_workers();
        self.audio_bridge.set_direct_media_streaming(None);
        // 切入新 VR 会话前递增媒体世代，拦截队列中残留的旧桌面帧/旧音频帧/旧排空控制帧
        self.advance_transport_media_epoch();

        let vr_video_tracks = vec![
            VideoTrack {
                track_id: left_track_id,
                display_or_eye_name: VR_EYE_TRACK_LEFT.to_owned(),
                codec_param: Some(VideoCodecParam {
                    codec: wire_codec,
                    coded_width: coded_w,
                    coded_height: coded_h,
                    bitrate_kbps: per_eye_kbps,
                    frame_rate: vr_cfg.refresh_rate,
                    slice_enabled: false,
                    gop: 0,
                    bit_depth: wire_bit_depth,
                }),
                transport: Some(TransportParam {
                    connection_type: ConnectionType::Tcp.as_i32(),
                    direction: TrackDirection::Send.as_i32(),
                    channel_id: u32::from(channels.video_feedback_channels[0]),
                }),
                framing: Some(StreamFramingParam {
                    mode: DEFAULT_STREAM_FRAMING_MODE,
                }),
                src_width: vr_cfg.src_eye_width,
                src_height: vr_cfg.src_eye_height,
                display_width: effective_w,
                display_height: effective_h,
            },
            VideoTrack {
                track_id: right_track_id,
                display_or_eye_name: VR_EYE_TRACK_RIGHT.to_owned(),
                codec_param: Some(VideoCodecParam {
                    codec: wire_codec,
                    coded_width: coded_w,
                    coded_height: coded_h,
                    bitrate_kbps: per_eye_kbps,
                    frame_rate: vr_cfg.refresh_rate,
                    slice_enabled: false,
                    gop: 0,
                    bit_depth: wire_bit_depth,
                }),
                transport: Some(TransportParam {
                    connection_type: ConnectionType::Tcp.as_i32(),
                    direction: TrackDirection::Send.as_i32(),
                    channel_id: u32::from(channels.video_feedback_channels[1]),
                }),
                framing: Some(StreamFramingParam {
                    mode: DEFAULT_STREAM_FRAMING_MODE,
                }),
                src_width: vr_cfg.src_eye_width,
                src_height: vr_cfg.src_eye_height,
                display_width: effective_w,
                display_height: effective_h,
            },
        ];

        let vr_bit_depth = if resolved_codec.is_10bit() { 10 } else { 8 };
        let vr_config_json = encode_vr_game_session_config_json_with_bit_depth(
            &self.config_store.streaming,
            vr_cfg.src_eye_width,
            vr_cfg.src_eye_height,
            vr_cfg.total_bitrate_mbps,
            f64::from(vr_cfg.refresh_rate),
            codec_profile_wire_name(resolved_codec),
            vr_bit_depth,
        )
        .unwrap_or_default();
        let audio_config_json =
            encode_audio_session_config_json(&self.config_store.streaming).unwrap_or_default();

        let pc_uptime_ms = MonotonicNs::now_non_negative_us() / 1_000;
        let vr_req_id = generate_short_wire_id();
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.latest_session_param_req_id = Some(vr_req_id.clone());
        }
        let session_req = SetStreamingSessionParamRequest {
            request_id: vr_req_id,
            action_type: SessionActionType::SteamVr.as_i32(),
            session_param: Some(SessionParam {
                session_id,
                session_name: DEFAULT_SESSION_NAME.to_owned(),
                audio_tracks,
                video_tracks: vr_video_tracks,
                control_track: Some(control_track),
                udp_probe,
            }),
            config_json: vr_config_json,
            audio_config_json,
        };

        self.reset_abr_for_active_mode();
        self.refresh_streaming_telemetry_metadata();
        self.push_streaming_telemetry();
        self.publish_state_snapshot();

        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StreamingDebugOptions(StreamingDebugOptionsEvent {
                mode: 2,
                pc_uptime_ms,
            }),
        ));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::SetStreamingSessionParamRequest(Box::new(session_req)),
        ));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StartSteamVrStreamingResponse(StartSteamVrStreamingResponse {
                request_id,
                result: Some(RpcResult::success()),
            }),
        ));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(
            UpdateSteamVrStateEvent {
                steamvr_state: SteamVrState::Streaming.as_i32(),
            },
        )));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::ChangeBodyTrackingState(ChangeBodyTrackingStateEvent { enabled: 0 }),
        ));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrApp(
            UpdateSteamVrAppEvent {
                state_or_valid: 1,
                app_title: "OpenXR Session".to_owned(),
                app_key: "pico.openxr".to_owned(),
            },
        )));

        self.sync_host_input_capture_config();
    }

    /// 响应头显主动发来的 `StopSteamVRStreamingRequest`：
    /// 按官方 `ProcessPeerStopSteamVRStreamingRequest` 时序依次下发过渡态 `SetStreamingSessionParamRequest`、
    /// `StopSteamVRStreamingResponse(Success)` 与 `UpdateSteamVRStateEvent(Standby=1)`，让头显立刻退出 VR 返回桌面。
    pub(in crate::daemon_core) fn handle_stop_steamvr_streaming_request(
        &mut self,
        request_id: String,
    ) {
        tracing::info!(
            target: super::LOG_TARGET,
            request_id = %request_id,
            "received StopSteamVRStreamingRequest from headset; tearing down VR stream to desktop"
        );
        self.pending_openxr_session_exit_deadline = None;
        let should_teardown_vr = self.authorized_session().is_some_and(|s| {
            s.wireless.active_mode == ActiveStreamingMode::VrStereo
                || s.wireless.has_draining_vr_workers()
        });
        if !should_teardown_vr {
            let Some(session) = self.authorized_session_mut() else {
                return;
            };
            session.wireless.hmd_launched_vr = false;
            session.wireless.steamvr_state = SteamVrState::Standby;
            self.publish_state_snapshot();
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                AuthCh1Event::StopSteamVrStreamingResponse(StopSteamVrStreamingResponse {
                    request_id,
                    result: Some(RpcResult::success()),
                }),
            ));
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(
                UpdateSteamVrStateEvent {
                    steamvr_state: SteamVrState::Standby.as_i32(),
                },
            )));
            return;
        }
        let Some((session_id, audio_tracks, control_track)) =
            self.authorized_session_mut().map(|session| {
                session.set_video_streaming_active(false);
                session.wireless.cancel_draining_vr_workers();
                if let Some(worker) = session.wireless.vr_worker.take() {
                    session.wireless.retire_vr_worker(worker);
                }
                session.wireless.last_stream_frame_at = None;
                session.wireless.udp_probe = None;
                session.wireless.hmd_vr_left_channel = None;
                session.wireless.hmd_vr_right_channel = None;
                session.tracking_ingestor.reset();
                session.wireless.hmd_launched_vr = false;
                session.wireless.steamvr_state = SteamVrState::Standby;
                session.wireless.active_mode = ActiveStreamingMode::Idle;
                session.wireless.streaming_telemetry = StreamingTelemetryView::default();
                (
                    session.wireless.session_id.clone(),
                    session.wireless.base_audio_tracks(),
                    session.wireless.base_control_track(),
                )
            })
        else {
            return;
        };
        self.collect_retiring_workers();
        self.audio_bridge.set_direct_media_streaming(None);
        // 在高优 control_tx 发送拆轨过渡帧前递增媒体世代，确保 media_rx 中积压的旧 VR 视频/音频/排空帧被写任务直接丢弃
        self.advance_transport_media_epoch();
        self.apply_hmd_link_telemetry_to_view();
        if let Err(err) = self.stage_stage2_inbound_channels(0) {
            tracing::warn!(
                target: super::LOG_TARGET,
                ?err,
                "failed to stage base inbound channels while handling StopSteamVRStreamingRequest"
            );
        }

        let pc_uptime_ms = MonotonicNs::now_non_negative_us() / 1_000;
        let tr_req_id = generate_short_wire_id();
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.latest_session_param_req_id = Some(tr_req_id.clone());
        }
        let transition_req = SetStreamingSessionParamRequest {
            request_id: tr_req_id,
            action_type: SessionActionType::Transition.as_i32(),
            session_param: Some(SessionParam {
                session_id,
                session_name: DEFAULT_SESSION_NAME.to_owned(),
                audio_tracks,
                video_tracks: Vec::new(),
                control_track: Some(control_track),
                udp_probe: None,
            }),
            config_json: String::new(),
            audio_config_json: String::new(),
        };

        self.push_streaming_telemetry();
        self.sync_host_input_capture_config();
        self.publish_state_snapshot();

        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::SetStreamingSessionParamRequest(Box::new(transition_req)),
        ));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StopSteamVrStreamingResponse(StopSteamVrStreamingResponse {
                request_id,
                result: Some(RpcResult::success()),
            }),
        ));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(
            UpdateSteamVrStateEvent {
                steamvr_state: SteamVrState::Standby.as_i32(),
            },
        )));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StreamingDebugOptions(StreamingDebugOptionsEvent {
                mode: 2,
                pc_uptime_ms,
            }),
        ));
    }

    /// 优雅退出 VR 串流并通知头显切回桌面流（严格按 `S10b` 时序）。
    pub fn exit_vr_streaming_to_desktop(&mut self) -> Result<(), String> {
        self.pending_openxr_session_exit_deadline = None;
        let draining_worker = {
            let Some(session) = self.authorized_session_mut() else {
                return Err(
                    "not in an authorized headset session; cannot exit VR streaming".to_owned(),
                );
            };
            session.set_video_streaming_active(false);
            // 取消任何先前仍在后台排空的旧 VR 退流线程，避免旧 Transition(T1) 在新 Transition(T2) 之后倒灌
            session.wireless.cancel_draining_vr_workers();
            let draining_worker = session.wireless.vr_worker.take();
            session.wireless.last_stream_frame_at = None;
            session.wireless.udp_probe = None;
            session.wireless.hmd_vr_left_channel = None;
            session.wireless.hmd_vr_right_channel = None;
            session.tracking_ingestor.reset();
            session.wireless.hmd_launched_vr = false;
            session.wireless.steamvr_state = SteamVrState::Standby;
            session.wireless.active_mode = ActiveStreamingMode::Idle;
            session.wireless.streaming_telemetry = StreamingTelemetryView::default();
            draining_worker
        };
        self.audio_bridge.set_direct_media_streaming(None);
        self.apply_hmd_link_telemetry_to_view();
        if let Err(err) = self.stage_stage2_inbound_channels(0) {
            tracing::warn!(
                target: super::LOG_TARGET,
                ?err,
                "failed to stage base inbound channels while transitioning from VR to desktop"
            );
        }

        let Some((session_id, audio_tracks, control_track)) = self.authorized_session().map(|s| {
            (
                s.wireless.session_id.clone(),
                s.wireless.base_audio_tracks(),
                s.wireless.base_control_track(),
            )
        }) else {
            return Ok(());
        };

        let pc_uptime_ms = MonotonicNs::now_non_negative_us() / 1_000;
        let tr_req_id = generate_short_wire_id();
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.latest_session_param_req_id = Some(tr_req_id.clone());
        }
        let transition_req = SetStreamingSessionParamRequest {
            request_id: tr_req_id,
            action_type: SessionActionType::Transition.as_i32(),
            session_param: Some(SessionParam {
                session_id,
                session_name: DEFAULT_SESSION_NAME.to_owned(),
                audio_tracks,
                video_tracks: Vec::new(),
                control_track: Some(control_track),
                udp_probe: None,
            }),
            config_json: String::new(),
            audio_config_json: String::new(),
        };

        let exit_envelopes = [
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(Box::new(
                transition_req,
            ))),
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(UpdateSteamVrStateEvent {
                steamvr_state: SteamVrState::Standby.as_i32(),
            })),
            Ch1EventEnvelope::Auth(AuthCh1Event::StreamingDebugOptions(
                StreamingDebugOptionsEvent {
                    mode: 2,
                    pc_uptime_ms,
                },
            )),
        ];

        // 先对外广播最新 Idle 快照再触发异步排空发送退出帧，避免对端已收到 Standby(1) 时 state_rx 仍残留 VrStereo
        self.push_streaming_telemetry();
        self.sync_host_input_capture_config();
        self.publish_state_snapshot();

        if let Some(worker) = draining_worker {
            let exit_frames: Vec<Bytes> = exit_envelopes
                .iter()
                .filter_map(|env| self.encode_ch1_outbound_frame(env))
                .collect();
            if let Some(session) = self.authorized_session_mut() {
                session
                    .wireless
                    .retire_vr_worker_draining(worker, exit_frames);
            }
            self.collect_retiring_workers();
        } else {
            // 直发高优 control_tx 退出帧前递增媒体世代，拦截已入队 media_rx 的旧 VR 视频/音频与旧排空 Transition(T1)
            self.advance_transport_media_epoch();
            for env in &exit_envelopes {
                self.send_ch1_envelope(env);
            }
        }

        Ok(())
    }

    pub(in crate::daemon_core) fn handle_set_streaming_session_param_response(
        &mut self,
        resp: SetStreamingSessionParamResponse,
    ) {
        if let Some(session) = self.authorized_session()
            && let Some(expected_id) = session.wireless.latest_session_param_req_id.as_deref()
            && expected_id != resp.request_id
        {
            tracing::info!(
                target: super::LOG_TARGET,
                resp_request_id = %resp.request_id,
                expected_request_id = %expected_id,
                resp_action = resp.action_type,
                current_mode = ?session.wireless.active_mode,
                "ignoring stale SetStreamingSessionParamResponse not matching latest in-flight request_id"
            );
            return;
        }

        // 头显已确认切换通道，此时再卸载旧入站媒体通道（避免在途包命中 DropUnregistered）
        self.commit_pending_inbound_channel_table();

        let peer_ip = self.peer_ip_addr();
        if let (Some(sp), Some(session)) = (&resp.session_param, self.authorized_session_mut()) {
            for at in &sp.audio_tracks {
                let Some(tp) = &at.transport else {
                    continue;
                };
                let Ok(ch_u8) = u8::try_from(tp.channel_id) else {
                    continue;
                };
                if !(1..=253).contains(&ch_u8) {
                    continue;
                }
                let is_speaker_downlink = at.track_id == session.wireless.audio_speaker_track_id
                    || tp.direction == TrackDirection::Recv.as_i32();
                if is_speaker_downlink {
                    session.wireless.hmd_audio_downlink_channel = Some(ch_u8);
                }
            }
            if let Some(ctrl) = &sp.control_track
                && let Some(tp) = &ctrl.transport
                && let Ok(ch_u8) = u8::try_from(tp.channel_id)
                && (1..=253).contains(&ch_u8)
            {
                session.wireless.hmd_control_channel = Some(ch_u8);
            }
            if let Some(udp) = &sp.udp_probe
                && let Ok(port_u16) = u16::try_from(udp.port)
                && port_u16 > 0
                && let Some(probe) = &session.wireless.udp_probe
            {
                probe.set_peer_target(SocketAddr::new(peer_ip, port_u16));
            }
            for vt in &sp.video_tracks {
                let Some(ch_u8) = vt
                    .transport
                    .as_ref()
                    .and_then(|tp| u8::try_from(tp.channel_id).ok())
                    .filter(|ch| (1..=253).contains(ch))
                else {
                    continue;
                };
                if vt.display_or_eye_name == VR_EYE_TRACK_LEFT
                    || vt.track_id == session.wireless.vr_left_track_id
                {
                    session.wireless.hmd_vr_left_channel = Some(ch_u8);
                } else if vt.display_or_eye_name == VR_EYE_TRACK_RIGHT
                    || vt.track_id == session.wireless.vr_right_track_id
                {
                    session.wireless.hmd_vr_right_channel = Some(ch_u8);
                } else if let Some(dt) =
                    session.wireless.desktop_tracks.iter_mut().find(|d| {
                        d.track_id == vt.track_id || d.display_id == vt.display_or_eye_name
                    })
                {
                    dt.hmd_video_channel = Some(ch_u8);
                }
            }
        }

        match SessionActionType::from_i32(resp.action_type) {
            Some(SessionActionType::Desktop) => {
                self.start_or_update_desktop_workers();
                self.sync_audio_streaming_activation();
            }
            Some(SessionActionType::SteamVr) => {
                self.start_vr_stereo_worker();
                self.sync_audio_streaming_activation();
                let (face_mode, _) = self
                    .config_store
                    .streaming
                    .game_face_tracking
                    .to_wire_pair();
                if face_mode > 0 {
                    self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                        AuthCh1Event::ChangeFaceTrackingState(ChangeFaceTrackingStateEvent {
                            enabled: 1,
                            face_tracking_mode: face_mode,
                        }),
                    ));
                }
                self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                    AuthCh1Event::ChangeHandTrackingState(ChangeHandTrackingStateEvent {
                        enabled: u32::from(self.config_store.streaming.game_hand_tracking),
                    }),
                ));
            }
            Some(SessionActionType::Transition) | None => {
                if let Some(session) = self.authorized_session_mut() {
                    session.set_video_streaming_active(false);
                    session.cursor_style_tracker.reset();
                    session.wireless.cancel_draining_vr_workers();
                    session.wireless.retire_all_desktop_workers();
                    if let Some(worker) = session.wireless.vr_worker.take() {
                        session.wireless.retire_vr_worker(worker);
                    }
                    session.wireless.last_stream_frame_at = None;
                    session.wireless.udp_probe = None;
                    session.wireless.active_mode = ActiveStreamingMode::Idle;
                    session.wireless.streaming_telemetry = StreamingTelemetryView::default();
                }
                self.collect_retiring_workers();
                self.audio_bridge.set_direct_media_streaming(None);
                self.advance_transport_media_epoch();
                self.apply_hmd_link_telemetry_to_view();
                self.push_streaming_telemetry();
                self.on_desktop_streaming_stopped();
                self.publish_state_snapshot();
            }
        }
    }
}
