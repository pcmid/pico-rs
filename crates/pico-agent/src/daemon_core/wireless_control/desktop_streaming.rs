use std::collections::BTreeSet;

use pico_ipc::control::{ActiveStreamingMode, StreamingTelemetryView};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::media::{
    align_hevc_dim_64, compute_desktop_bitrate_kbps, encode_audio_session_config_json,
    encode_desktop_session_config_json,
};
use pico_protocol::messages::{
    ChangeDisplayStreamingParamRequest, ChangeDisplayStreamingParamResponse, DEFAULT_SESSION_NAME,
    RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM, RpcResult, SessionActionType, SessionParam,
    SetStreamingSessionParamRequest, StartDisplayStreamingRequest, StartDisplayStreamingResponse,
    StopDisplayStreamingResponse,
};

use crate::capabilities::{PHYSICAL_DESKTOP_MAX_STREAM_FPS, clamp_desktop_stream_fps};
use crate::daemon_core::DaemonCore;
use crate::daemon_core::session_state::{NegotiatedDesktopTrack, generate_short_wire_id};
use crate::udp_probe::UdpProbeMode;
use crate::video_encoder::VideoCodecProfile;
use crate::wireless_stream::resolve_supported_codec_profile;

impl DaemonCore {
    pub(in crate::daemon_core) fn handle_start_display_streaming_request(
        &mut self,
        req: StartDisplayStreamingRequest,
    ) {
        let has_encoder = !self
            .host_capabilities
            .video_and_memory
            .supported_codecs
            .is_empty();
        if !has_encoder || req.streaming_params.is_empty() {
            let resp = StartDisplayStreamingResponse {
                request_id: req.request_id,
                result: Some(RpcResult::new(
                    RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM,
                    "Invalid Streaming Content Param",
                )),
                streaming_params: Vec::new(),
            };
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                AuthCh1Event::StartDisplayStreamingResponse(resp),
            ));
            return;
        }

        let desktop_codec = self
            .ensure_default_gpu_context()
            .ok()
            .and_then(|ctx| resolve_supported_codec_profile(&ctx, VideoCodecProfile::Hevc8Bit))
            .unwrap_or(VideoCodecProfile::Hevc8Bit);

        let (virtual_ids, mut staged_tracks) = match self.authorized_session() {
            Some(session) => (
                session
                    .virtual_displays
                    .iter()
                    .map(|d| d.display_id.clone())
                    .collect::<BTreeSet<String>>(),
                session.wireless.desktop_tracks.clone(),
            ),
            None => return,
        };

        for param in &req.streaming_params {
            let vis_w = param
                .resolution
                .as_ref()
                .map_or(1920, |r| (r.width.round() as u32).max(64) & !1);
            let vis_h = param
                .resolution
                .as_ref()
                .map_or(1080, |r| (r.height.round() as u32).max(64) & !1);
            let is_hevc = matches!(
                desktop_codec,
                VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit
            );
            let coded_w = if is_hevc {
                align_hevc_dim_64(vis_w)
            } else {
                vis_w
            };
            let coded_h = if is_hevc {
                align_hevc_dim_64(vis_h)
            } else {
                vis_h
            };
            let is_virtual = virtual_ids.contains(&param.display_id);
            let fps = clamp_desktop_stream_fps(param.frame_rate, is_virtual);
            let default_bitrate_kbps = compute_desktop_bitrate_kbps(vis_w, vis_h, fps);
            let bitrate_kbps = if param.bitrate_kbps > 0 {
                if !is_virtual && param.frame_rate > PHYSICAL_DESKTOP_MAX_STREAM_FPS {
                    param.bitrate_kbps.min(default_bitrate_kbps)
                } else {
                    param.bitrate_kbps
                }
            } else {
                default_bitrate_kbps
            };

            if let Some(existing) = staged_tracks
                .iter_mut()
                .find(|t| t.display_id == param.display_id)
            {
                existing.is_virtual = is_virtual;
                existing.visible_width = vis_w;
                existing.visible_height = vis_h;
                existing.coded_width = coded_w;
                existing.coded_height = coded_h;
                existing.frame_rate = fps;
                existing.bitrate_kbps = bitrate_kbps;
            } else {
                staged_tracks.push(NegotiatedDesktopTrack {
                    track_id: generate_short_wire_id(),
                    display_id: param.display_id.clone(),
                    is_virtual,
                    visible_width: vis_w,
                    visible_height: vis_h,
                    coded_width: coded_w,
                    coded_height: coded_h,
                    frame_rate: fps,
                    bitrate_kbps,
                    pc_feedback_channel: 0,
                    hmd_video_channel: None,
                });
            }
        }

        let channels = match self.stage_stage2_inbound_channels(staged_tracks.len()) {
            Ok(ch) => ch,
            Err(err) => {
                tracing::error!(
                    target: super::LOG_TARGET,
                    ?err,
                    tracks = staged_tracks.len(),
                    "Stage 2 desktop channel allocation failed"
                );
                let resp = StartDisplayStreamingResponse {
                    request_id: req.request_id,
                    result: Some(RpcResult::new(
                        RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM,
                        format!("Channel allocation failed: {err}"),
                    )),
                    streaming_params: Vec::new(),
                };
                self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                    AuthCh1Event::StartDisplayStreamingResponse(resp),
                ));
                return;
            }
        };
        for (track, &fb_ch) in staged_tracks
            .iter_mut()
            .zip(&channels.video_feedback_channels)
        {
            track.pc_feedback_channel = fb_ch;
        }

        let display_ids: Vec<String> = req
            .streaming_params
            .iter()
            .map(|p| p.display_id.clone())
            .collect();
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.cancel_draining_vr_workers();
            if let Some(vr_worker) = session.wireless.vr_worker.take() {
                session.wireless.retire_vr_worker(vr_worker);
            }
            session.wireless.hmd_launched_vr = false;
            session.wireless.desktop_codec = desktop_codec;
            session.wireless.desktop_tracks = staged_tracks;
            let active_tracks = session.wireless.desktop_tracks.len().max(1) as u32;
            for worker in session.wireless.desktop_workers.values() {
                worker.update_active_video_tracks(active_tracks);
            }
            session.mark_display_streaming_started(&display_ids);
        }
        self.collect_retiring_workers();

        let udp_probe = self.bind_fresh_udp_probe(UdpProbeMode::Desktop);
        let config_json =
            encode_desktop_session_config_json(&self.config_store.streaming).unwrap_or_default();
        let audio_config_json =
            encode_audio_session_config_json(&self.config_store.streaming).unwrap_or_default();
        let video_tracks = self.build_desktop_video_tracks();

        let Some((session_id, audio_tracks, control_track, sanitized_params, was_desktop)) =
            self.authorized_session_mut().map(|session| {
                let was_desktop = session.wireless.active_mode == ActiveStreamingMode::Desktop;
                session.wireless.active_mode = ActiveStreamingMode::Desktop;
                (
                    session.wireless.session_id.clone(),
                    session.wireless.base_audio_tracks(),
                    session.wireless.base_control_track(),
                    Self::sanitize_desktop_response_params(
                        &req.streaming_params,
                        &session.wireless.desktop_tracks,
                    ),
                    was_desktop,
                )
            })
        else {
            return;
        };

        let sess_req_id = generate_short_wire_id();
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.latest_session_param_req_id = Some(sess_req_id.clone());
        }
        let session_req = SetStreamingSessionParamRequest {
            request_id: sess_req_id,
            action_type: SessionActionType::Desktop.as_i32(),
            session_param: Some(SessionParam {
                session_id,
                session_name: DEFAULT_SESSION_NAME.to_owned(),
                audio_tracks,
                video_tracks,
                control_track: Some(control_track),
                udp_probe,
            }),
            config_json,
            audio_config_json,
        };
        let resp = StartDisplayStreamingResponse {
            request_id: req.request_id,
            result: Some(RpcResult::success()),
            streaming_params: sanitized_params,
        };

        if !was_desktop {
            // 从 Idle/VR 首次切入桌面流前停掉旧音频并递增媒体世代，拦截队列中残留的旧 VR 帧/旧排空控制帧
            self.audio_bridge.set_direct_media_streaming(None);
            self.advance_transport_media_epoch();
        }

        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::SetStreamingSessionParamRequest(Box::new(session_req)),
        ));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StartDisplayStreamingResponse(resp),
        ));

        if was_desktop {
            self.sync_abr_settings_and_apply();
            if let Some(target_kbps) = self
                .authorized_session()
                .map(|s| s.wireless.abr.target_kbps())
            {
                self.apply_abr_target_bitrate_online(target_kbps);
            }
        } else {
            self.reset_abr_for_active_mode();
        }
        self.refresh_streaming_telemetry_metadata();
        self.push_streaming_telemetry();
        self.sync_host_input_capture_config();
        self.publish_state_snapshot();
    }

    pub(in crate::daemon_core) fn handle_change_display_streaming_param_request(
        &mut self,
        req: ChangeDisplayStreamingParamRequest,
    ) {
        if req.streaming_params.is_empty() {
            let resp = ChangeDisplayStreamingParamResponse {
                request_id: req.request_id,
                result: Some(RpcResult::new(
                    RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM,
                    "Invalid Streaming Content Param",
                )),
                streaming_params: Vec::new(),
            };
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                AuthCh1Event::ChangeDisplayStreamingParamResponse(resp),
            ));
            return;
        }

        if let Some(session) = self.authorized_session_mut() {
            let desktop_codec = session.wireless.desktop_codec;
            let mut updated_workers: Vec<(String, u32, u32, u32, u32)> = Vec::new();
            for param in &req.streaming_params {
                let vis_w = param
                    .resolution
                    .as_ref()
                    .map_or(1920, |r| (r.width.round() as u32).max(64) & !1);
                let vis_h = param
                    .resolution
                    .as_ref()
                    .map_or(1080, |r| (r.height.round() as u32).max(64) & !1);
                let is_hevc = matches!(
                    desktop_codec,
                    VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit
                );
                let coded_w = if is_hevc {
                    align_hevc_dim_64(vis_w)
                } else {
                    vis_w
                };
                let coded_h = if is_hevc {
                    align_hevc_dim_64(vis_h)
                } else {
                    vis_h
                };
                if let Some(track) = session
                    .wireless
                    .desktop_tracks
                    .iter_mut()
                    .find(|t| t.display_id == param.display_id)
                {
                    let fps = clamp_desktop_stream_fps(param.frame_rate, track.is_virtual);
                    let default_bitrate_kbps = compute_desktop_bitrate_kbps(vis_w, vis_h, fps);
                    let bitrate_kbps = if param.bitrate_kbps > 0 {
                        if !track.is_virtual && param.frame_rate > PHYSICAL_DESKTOP_MAX_STREAM_FPS {
                            param.bitrate_kbps.min(default_bitrate_kbps)
                        } else {
                            param.bitrate_kbps
                        }
                    } else {
                        default_bitrate_kbps
                    };
                    track.visible_width = vis_w;
                    track.visible_height = vis_h;
                    track.coded_width = coded_w;
                    track.coded_height = coded_h;
                    track.frame_rate = fps;
                    track.bitrate_kbps = bitrate_kbps;
                    updated_workers.push((
                        track.display_id.clone(),
                        vis_w,
                        vis_h,
                        fps,
                        bitrate_kbps,
                    ));
                }
            }
            for (did, vis_w, vis_h, fps, bitrate_kbps) in updated_workers {
                if let Some(worker) = session.wireless.desktop_workers.get(&did) {
                    worker.reconfigure(vis_w, vis_h, fps, bitrate_kbps);
                }
            }
        }

        let udp_probe = self
            .current_udp_probe_param()
            .or_else(|| self.bind_fresh_udp_probe(UdpProbeMode::Desktop));
        let video_tracks = self.build_desktop_video_tracks();
        let Some((session_id, audio_tracks, control_track, sanitized_params)) =
            self.authorized_session().map(|s| {
                (
                    s.wireless.session_id.clone(),
                    s.wireless.base_audio_tracks(),
                    s.wireless.base_control_track(),
                    Self::sanitize_desktop_response_params(
                        &req.streaming_params,
                        &s.wireless.desktop_tracks,
                    ),
                )
            })
        else {
            return;
        };

        let sess_req_id = generate_short_wire_id();
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.latest_session_param_req_id = Some(sess_req_id.clone());
        }
        let session_req = SetStreamingSessionParamRequest {
            request_id: sess_req_id,
            action_type: SessionActionType::Desktop.as_i32(),
            session_param: Some(SessionParam {
                session_id,
                session_name: DEFAULT_SESSION_NAME.to_owned(),
                audio_tracks,
                video_tracks,
                control_track: Some(control_track),
                udp_probe,
            }),
            config_json: String::new(),
            audio_config_json: String::new(),
        };
        let resp = ChangeDisplayStreamingParamResponse {
            request_id: req.request_id,
            result: Some(RpcResult::success()),
            streaming_params: sanitized_params,
        };

        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::SetStreamingSessionParamRequest(Box::new(session_req)),
        ));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::ChangeDisplayStreamingParamResponse(resp),
        ));

        self.sync_abr_settings_and_apply();
        if let Some(target_kbps) = self
            .authorized_session()
            .map(|s| s.wireless.abr.target_kbps())
        {
            self.apply_abr_target_bitrate_online(target_kbps);
        }
        self.refresh_streaming_telemetry_metadata();
        self.push_streaming_telemetry();
        self.publish_state_snapshot();
    }

    pub(in crate::daemon_core) fn handle_stop_display_streaming_request(
        &mut self,
        request_id: String,
        display_id: String,
    ) {
        let has_remaining_tracks = {
            let Some(session) = self.authorized_session_mut() else {
                return;
            };
            if display_id.is_empty() {
                session.cursor_style_tracker.reset();
                session.wireless.retire_all_desktop_workers();
                session.wireless.desktop_tracks.clear();
            } else {
                if let Some(worker) = session.wireless.desktop_workers.remove(&display_id) {
                    session.wireless.retire_desktop_worker(worker);
                }
                session
                    .wireless
                    .desktop_track_pushed_frames
                    .remove(&display_id);
                session.wireless.desktop_track_live_fps.remove(&display_id);
                session
                    .wireless
                    .desktop_track_last_frame_at
                    .remove(&display_id);
                session
                    .wireless
                    .desktop_tracks
                    .retain(|t| t.display_id != display_id);
            }
            session.mark_display_streaming_stopped(&display_id);
            !session.wireless.desktop_tracks.is_empty()
        };
        self.collect_retiring_workers();
        if !display_id.is_empty() && has_remaining_tracks {
            self.remove_desktop_cursor_display(&display_id);
        }

        let resp = StopDisplayStreamingResponse {
            request_id,
            result: Some(RpcResult::success()),
        };

        if has_remaining_tracks {
            if let Err(err) = self.sync_desktop_track_feedback_channels() {
                tracing::error!(
                    target: super::LOG_TARGET,
                    ?err,
                    "failed to rebind remaining desktop feedback channels after stopping single display"
                );
            }
            let udp_probe = self.current_udp_probe_param();
            let video_tracks = self.build_desktop_video_tracks();
            let Some((session_id, audio_tracks, control_track)) =
                self.authorized_session_mut().map(|session| {
                    session.wireless.active_mode = ActiveStreamingMode::Desktop;
                    (
                        session.wireless.session_id.clone(),
                        session.wireless.base_audio_tracks(),
                        session.wireless.base_control_track(),
                    )
                })
            else {
                return;
            };
            let reneg_req_id = generate_short_wire_id();
            if let Some(session) = self.authorized_session_mut() {
                session.wireless.latest_session_param_req_id = Some(reneg_req_id.clone());
            }
            let renegotiate_req = SetStreamingSessionParamRequest {
                request_id: reneg_req_id,
                action_type: SessionActionType::Desktop.as_i32(),
                session_param: Some(SessionParam {
                    session_id,
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks,
                    video_tracks,
                    control_track: Some(control_track),
                    udp_probe,
                }),
                config_json: String::new(),
                audio_config_json: String::new(),
            };
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                AuthCh1Event::SetStreamingSessionParamRequest(Box::new(renegotiate_req)),
            ));
            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                AuthCh1Event::StopDisplayStreamingResponse(resp),
            ));

            self.sync_abr_settings_and_apply();
            if let Some(target_kbps) = self
                .authorized_session()
                .map(|s| s.wireless.abr.target_kbps())
            {
                self.apply_abr_target_bitrate_online(target_kbps);
            }
            self.refresh_streaming_telemetry_metadata();
            self.push_streaming_telemetry();
            self.publish_state_snapshot();
            return;
        }

        if let Some(session) = self.authorized_session_mut() {
            session.cursor_style_tracker.reset();
            session.wireless.retire_all_desktop_workers();
            session.wireless.last_stream_frame_at = None;
            session.wireless.udp_probe = None;
        }
        self.collect_retiring_workers();
        self.audio_bridge.set_direct_media_streaming(None);
        // 停止全部桌面流并直发 Transition 前递增媒体世代，避免旧桌面视频/音频帧在 Transition 之后倒灌
        self.advance_transport_media_epoch();
        if let Err(err) = self.stage_stage2_inbound_channels(0) {
            tracing::warn!(
                target: super::LOG_TARGET,
                ?err,
                "failed to stage Stage 2 base inbound channels after stopping all desktop streams"
            );
        }

        let Some((session_id, audio_tracks, control_track)) =
            self.authorized_session_mut().map(|session| {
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

        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::SetStreamingSessionParamRequest(Box::new(transition_req)),
        ));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StopDisplayStreamingResponse(resp),
        ));

        self.apply_hmd_link_telemetry_to_view();
        self.push_streaming_telemetry();
        self.on_desktop_streaming_stopped();
        self.publish_state_snapshot();
    }
}
