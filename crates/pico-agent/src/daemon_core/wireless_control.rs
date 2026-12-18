use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use bytes::Bytes;
use pico_ipc::control::{ActiveStreamingMode, StreamingTelemetryView};
use pico_ipc::time::MonotonicNs;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::config::{OpenXrRuntimeChoice, PeerConfigPatch, parse_peer_config_json};
use pico_protocol::media::{
    align_hevc_dim_64, compute_auto_rate_panel_qos_ratio,
    compute_auto_rate_panel_qos_ratio_for_kbps, compute_desktop_bitrate_kbps,
    encode_audio_session_config_json, encode_auto_rate_panel_json,
    encode_desktop_session_config_json, encode_vr_game_session_config_json_with_bit_depth,
};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ChangeBodyTrackingStateEvent, ChangeConfigEvent,
    ChangeDisplayStreamingParamRequest, ChangeDisplayStreamingParamResponse,
    ChangeFaceTrackingStateEvent, ChangeHandTrackingStateEvent, CloseDisplayRequest,
    ConnectionType, DEFAULT_SESSION_NAME, DEFAULT_STREAM_FRAMING_MODE, DEFAULT_UDP_PROBE_MODE,
    DisplayResolution, DisplayStreamingParam, LaunchSteamVrResponse,
    RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM, RpcResult, SessionActionType, SessionParam,
    SetDisplayResolutionRequest, SetDisplayResolutionResponse, SetStreamingSessionParamRequest,
    SetStreamingSessionParamResponse, StartDisplayStreamingRequest, StartDisplayStreamingResponse,
    StartSteamVrStreamingResponse, SteamVrState, StopDisplayStreamingResponse, StreamFramingParam,
    StreamingDebugOptionsEvent, TrackDirection, TransportParam, UdpProbeParam,
    UpdateSteamVrAppEvent, UpdateSteamVrStateEvent, VR_EYE_TRACK_LEFT, VR_EYE_TRACK_RIGHT,
    VideoBitDepthKind, VideoCodecParam, VideoTrack,
};
use pico_protocol::tracking::{SessionControlEvent, encode_session_control_mux_frame};
use tokio::sync::mpsc;

use super::session_state::{NegotiatedDesktopTrack, Stage2LocalChannels, generate_short_wire_id};
use super::{DaemonCore, VirtualDisplayAsyncCompleted};
use crate::capabilities::{PHYSICAL_DESKTOP_MAX_STREAM_FPS, clamp_desktop_stream_fps};
use crate::channel_table::{ChannelBindError, DEFAULT_PDC_RESERVED_CHANNEL, MediaChannelRole};
use crate::connection_slot::{AuthorizedSession, ConnectionSlot, MAX_VIRTUAL_DISPLAYS};
use crate::desktop_capture::DesktopCaptureConfig;
use crate::gpu_vulkan::VulkanGpuContext;
use crate::host_input_capture::HostCaptureDeactivateReason;
use crate::protocol_session::ActiveTransportHandle;
use crate::udp_probe::{UdpProbeHandle, UdpProbeMode, generate_probe_session_id};
use crate::video_encoder::VideoCodecProfile;
use crate::virtual_display::{
    DEFAULT_VIRTUAL_DISPLAY_HEIGHT, DEFAULT_VIRTUAL_DISPLAY_WIDTH, ManagedVirtualDisplay,
    VirtualDisplayCaptureHandle, VirtualDisplayError, VirtualOutputCreateRequest,
};
use crate::wireless_stream::{
    DesktopFrameProviderFactory, DesktopStreamWorkerParams, DesktopWirelessWorker,
    DesktopWorkerCaptureSource, VrStereoWirelessWorker, VrStereoWorkerParams,
    codec_profile_to_wire_kind, codec_profile_wire_name, resolve_supported_codec_profile,
    resolve_supported_codec_profile_for_host,
};

impl DaemonCore {
    pub(super) fn ensure_default_gpu_context(&mut self) -> Result<Arc<VulkanGpuContext>, String> {
        if let Some(existing) = self.vulkan_contexts.values().next() {
            return Ok(Arc::clone(existing));
        }
        let created = VulkanGpuContext::new_default()
            .map_err(|err| format!("failed to initialize default Vulkan GPU context: {err}"))?;
        self.vulkan_contexts
            .insert(created.device_uuid(), Arc::clone(&created));
        Ok(created)
    }

    pub(super) fn peer_ip_addr(&self) -> IpAddr {
        if let Some(t) = &self.active_transport {
            return t.peer_addr.ip();
        }
        self.connection
            .peer_ip()
            .and_then(|s| s.parse::<IpAddr>().ok())
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
    }

    fn build_stage2_inbound_channel_plan(
        &self,
        video_track_count: usize,
    ) -> Result<(crate::channel_table::ChannelTable, Stage2LocalChannels), ChannelBindError> {
        let mut staged = self.channel_table.clone();
        staged.unbind_all_media_channels();
        let audio_mic_recv_ch =
            staged.allocate_authorized_media_channel(MediaChannelRole::HeadsetMicInbound)?;
        let control_ch =
            staged.allocate_authorized_media_channel(MediaChannelRole::TrackingStream)?;
        let mut video_feedback_channels = Vec::with_capacity(video_track_count);
        for idx in 0..video_track_count {
            let track_idx = u8::try_from(idx).map_err(|_| ChannelBindError::NoAvailableChannel)?;
            let ch = staged
                .allocate_authorized_media_channel(MediaChannelRole::VideoFeedback(track_idx))?;
            video_feedback_channels.push(ch);
        }
        let audio_speaker_send_ch =
            staged.suggest_outbound_only_channel(DEFAULT_PDC_RESERVED_CHANNEL)?;
        Ok((
            staged,
            Stage2LocalChannels {
                audio_speaker_send_ch,
                audio_mic_recv_ch,
                control_ch,
                video_feedback_channels,
            },
        ))
    }

    pub(super) fn rebind_stage2_inbound_channels(
        &mut self,
        video_track_count: usize,
    ) -> Result<Stage2LocalChannels, ChannelBindError> {
        let (target_table, channels) = self.build_stage2_inbound_channel_plan(video_track_count)?;
        self.channel_table = target_table;
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.pending_inbound_channel_table = None;
            session.wireless.pc_audio_speaker_channel = channels.audio_speaker_send_ch;
            session.wireless.pc_audio_mic_channel = channels.audio_mic_recv_ch;
            session.wireless.pc_control_channel = channels.control_ch;
        }
        Ok(channels)
    }

    /// 发出 `SetStreamingSessionParamRequest` 前暂存新目标通道表并将新通道并入当前表（保留旧入站通道），
    /// 等收到头显 `SetStreamingSessionParamResponse` 后再由 [`Self::commit_pending_inbound_channel_table`] 卸载旧通道。
    pub(super) fn stage_stage2_inbound_channels(
        &mut self,
        video_track_count: usize,
    ) -> Result<Stage2LocalChannels, ChannelBindError> {
        let (target_table, channels) = self.build_stage2_inbound_channel_plan(video_track_count)?;
        self.channel_table.merge_media_channels_from(&target_table);
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.pending_inbound_channel_table = Some(target_table);
            session.wireless.pc_audio_speaker_channel = channels.audio_speaker_send_ch;
            session.wireless.pc_audio_mic_channel = channels.audio_mic_recv_ch;
            session.wireless.pc_control_channel = channels.control_ch;
        }
        Ok(channels)
    }

    pub(super) fn commit_pending_inbound_channel_table(&mut self) {
        if let Some(target_table) = self
            .authorized_session_mut()
            .and_then(|s| s.wireless.pending_inbound_channel_table.take())
        {
            self.channel_table = target_table;
        }
    }

    pub(super) fn sync_desktop_track_feedback_channels(&mut self) -> Result<(), ChannelBindError> {
        let count = self
            .authorized_session()
            .map_or(0, |s| s.wireless.desktop_tracks.len());
        let channels = self.stage_stage2_inbound_channels(count)?;
        if let Some(session) = self.authorized_session_mut() {
            for (track, &fb_ch) in session
                .wireless
                .desktop_tracks
                .iter_mut()
                .zip(&channels.video_feedback_channels)
            {
                track.pc_feedback_channel = fb_ch;
            }
            let active_tracks = count.max(1) as u32;
            for worker in session.wireless.desktop_workers.values() {
                worker.update_active_video_tracks(active_tracks);
            }
        }
        Ok(())
    }

    pub(super) fn handle_closed_displays_stream_cleanup(&mut self, closed_ids: &[String]) {
        let (removed_any, remaining_empty) = {
            let Some(session) = self.authorized_session_mut() else {
                return;
            };
            let mut removed_any = false;
            for closed_id in closed_ids {
                if let Some(worker) = session.wireless.desktop_workers.remove(closed_id) {
                    session.wireless.retire_desktop_worker(worker);
                    removed_any = true;
                }
                session
                    .wireless
                    .desktop_track_pushed_frames
                    .remove(closed_id);
                session.wireless.desktop_track_live_fps.remove(closed_id);
                session
                    .wireless
                    .desktop_track_last_frame_at
                    .remove(closed_id);
                let before = session.wireless.desktop_tracks.len();
                session
                    .wireless
                    .desktop_tracks
                    .retain(|t| t.display_id != *closed_id);
                if session.wireless.desktop_tracks.len() != before {
                    removed_any = true;
                }
            }
            (removed_any, session.wireless.desktop_tracks.is_empty())
        };
        self.collect_retiring_workers();

        if !removed_any {
            for closed_id in closed_ids {
                self.remove_desktop_cursor_display(closed_id);
            }
            return;
        }
        if remaining_empty {
            if let Some(session) = self.authorized_session_mut() {
                session.set_video_streaming_active(false);
            }
            self.stop_all_wireless_streaming();
            if let Err(err) = self.rebind_stage2_inbound_channels(0) {
                tracing::warn!(
                    ?err,
                    "failed to rebind base inbound channels after closing last desktop display"
                );
            }
            return;
        }
        for closed_id in closed_ids {
            self.remove_desktop_cursor_display(closed_id);
        }
        if let Err(err) = self.sync_desktop_track_feedback_channels() {
            tracing::error!(
                ?err,
                "failed to rebind remaining desktop feedback channels after closing virtual display"
            );
        }
        let udp_probe = self.current_udp_probe_param();
        let video_tracks = self.build_desktop_video_tracks();
        let Some((session_id, audio_tracks, control_track)) =
            self.authorized_session().map(|s| {
                (
                    s.wireless.session_id.clone(),
                    s.wireless.base_audio_tracks(),
                    s.wireless.base_control_track(),
                )
            })
        else {
            return;
        };
        let req_id = generate_short_wire_id();
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.latest_session_param_req_id = Some(req_id.clone());
        }
        let session_req = SetStreamingSessionParamRequest {
            request_id: req_id,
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
            AuthCh1Event::SetStreamingSessionParamRequest(Box::new(session_req)),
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
    }

    fn bind_fresh_udp_probe(&mut self, mode: UdpProbeMode) -> Option<UdpProbeParam> {
        let probe_session_id = generate_probe_session_id();
        let stats_tx = match &self.udp_probe_stats_tx {
            Some(tx) => tx.clone(),
            None => {
                let (tx, _rx) = mpsc::channel(1);
                tx
            }
        };
        let peer_ip = self.peer_ip_addr();
        let session = self.authorized_session_mut()?;
        match UdpProbeHandle::bind_sync_for_peer_ip(peer_ip, probe_session_id, mode, stats_tx) {
            Ok(handle) => {
                let port = u32::from(handle.local_port());
                session.wireless.udp_probe = Some(handle);
                Some(UdpProbeParam {
                    port,
                    probe_session_id,
                    mode_or_version: DEFAULT_UDP_PROBE_MODE,
                })
            }
            Err(err) => {
                tracing::warn!(?err, "failed to bind PUPB unicast UDP probe port");
                session.wireless.udp_probe = None;
                None
            }
        }
    }

    fn current_udp_probe_param(&self) -> Option<UdpProbeParam> {
        self.authorized_session()
            .and_then(|s| s.wireless.udp_probe.as_ref())
            .map(|p| UdpProbeParam {
                port: u32::from(p.local_port()),
                probe_session_id: p.probe_session_id(),
                mode_or_version: DEFAULT_UDP_PROBE_MODE,
            })
    }

    fn sanitize_desktop_response_params(
        params: &[DisplayStreamingParam],
        tracks: &[NegotiatedDesktopTrack],
    ) -> Vec<DisplayStreamingParam> {
        params
            .iter()
            .map(|p| {
                let mut cloned = p.clone();
                if let Some(track) = tracks.iter().find(|t| t.display_id == p.display_id) {
                    cloned.frame_rate = track.frame_rate;
                    cloned.bitrate_kbps = track.bitrate_kbps;
                }
                cloned.reason = Some(RpcResult::success());
                if let Some(cap) = &mut cloned.capture_resolution {
                    cap.scale = 0.0;
                } else if let Some(res) = &cloned.resolution {
                    cloned.capture_resolution = Some(DisplayResolution {
                        width: res.width,
                        height: res.height,
                        scale: 0.0,
                    });
                }
                cloned
            })
            .collect()
    }

    fn build_desktop_video_tracks(&self) -> Vec<VideoTrack> {
        let Some(session) = self.authorized_session() else {
            return Vec::new();
        };
        let wire_codec = codec_profile_to_wire_kind(session.wireless.desktop_codec).as_i32();
        session
            .wireless
            .desktop_tracks
            .iter()
            .map(|t| VideoTrack {
                track_id: t.track_id.clone(),
                display_or_eye_name: t.display_id.clone(),
                codec_param: Some(VideoCodecParam {
                    codec: wire_codec,
                    coded_width: t.coded_width,
                    coded_height: t.coded_height,
                    bitrate_kbps: t.bitrate_kbps,
                    frame_rate: t.frame_rate,
                    ..Default::default()
                }),
                transport: Some(TransportParam {
                    connection_type: ConnectionType::Tcp.as_i32(),
                    direction: TrackDirection::Send.as_i32(),
                    channel_id: u32::from(t.pc_feedback_channel),
                }),
                framing: Some(StreamFramingParam {
                    mode: DEFAULT_STREAM_FRAMING_MODE,
                }),
                src_width: t.visible_width,
                src_height: t.visible_height,
                display_width: t.visible_width,
                display_height: t.visible_height,
            })
            .collect()
    }

    pub(super) fn handle_add_virtual_display_request(&mut self, req: AddVirtualDisplayRequest) {
        let manager_available = self.virtual_display_manager.is_available();
        let has_async_vdisp_tx = self.vdisp_op_tx.is_some();
        let allocated = {
            let Some(session) = self.authorized_session_mut() else {
                return;
            };
            if session.virtual_displays.len() + session.in_flight_vdisp_creates.len()
                >= MAX_VIRTUAL_DISPLAYS
            {
                Err(AuthorizedSession::reject_add_virtual_display(
                    &req.request_id,
                    "Virtual display limit reached",
                ))
            } else if !manager_available {
                tracing::warn!(
                    request_id = %req.request_id,
                    "rejected AddVirtualDisplayRequest: no standard virtual display backend is available in current desktop session"
                );
                Err(AuthorizedSession::reject_add_virtual_display(
                    &req.request_id,
                    "Virtual display creation is not supported in the current desktop environment",
                ))
            } else {
                let session_gen = session.media_generation();
                let (slot_id, name, origin_x, fps) =
                    session.allocate_virtual_display_slot(req.frame_rate);
                if has_async_vdisp_tx {
                    session.in_flight_vdisp_creates.insert(slot_id.clone());
                }
                Ok((session_gen, slot_id, name, origin_x, fps))
            }
        };

        let (session_gen, slot_display_id, requested_name, suggested_origin_x, frame_rate) =
            match allocated {
                Ok(tuple) => tuple,
                Err(reject) => {
                    self.send_ch1_envelope(&reject);
                    return;
                }
            };

        let create_req = VirtualOutputCreateRequest {
            requested_name,
            width: DEFAULT_VIRTUAL_DISPLAY_WIDTH,
            height: DEFAULT_VIRTUAL_DISPLAY_HEIGHT,
            refresh_hz: frame_rate,
            origin_x: suggested_origin_x,
            origin_y: 0,
        };

        if let Some(tx) = self.vdisp_op_tx.clone() {
            let manager = Arc::clone(&self.virtual_display_manager);
            let request_id = req.request_id;
            tokio::task::spawn_blocking(move || {
                let result = manager.create_display(&slot_display_id, &create_req);
                let created_ok = result.is_ok();
                if tx
                    .blocking_send(VirtualDisplayAsyncCompleted::Created {
                        session_gen,
                        request_id,
                        slot_display_id: slot_display_id.clone(),
                        result,
                    })
                    .is_err()
                    && created_ok
                {
                    tracing::warn!(
                        display_id = %slot_display_id,
                        "daemon event loop exited before receiving created virtual display; closing orphaned output"
                    );
                    let _ = manager.close_display(&slot_display_id);
                }
            });
            return;
        }

        let result = self
            .virtual_display_manager
            .create_display(&slot_display_id, &create_req);
        self.complete_virtual_display_create(session_gen, req.request_id, slot_display_id, result);
    }

    fn complete_virtual_display_create(
        &mut self,
        session_gen: u64,
        request_id: String,
        slot_display_id: String,
        result: Result<ManagedVirtualDisplay, VirtualDisplayError>,
    ) {
        if let Some(session) = self.authorized_session_mut()
            && session.media_generation() == session_gen
        {
            session.in_flight_vdisp_creates.remove(&slot_display_id);
        }
        if self.active_authorized_session_gen() != Some(session_gen) {
            if result.is_ok() {
                tracing::info!(
                    display_id = %slot_display_id,
                    session_gen,
                    "session changed or disconnected during async virtual display creation; rolling back output"
                );
                let manager = Arc::clone(&self.virtual_display_manager);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn_blocking(move || {
                        let _ = manager.close_display(&slot_display_id);
                    });
                } else {
                    let _ = manager.close_display(&slot_display_id);
                }
            }
            return;
        }

        let managed = match result {
            Ok(managed) => managed,
            Err(err) => {
                tracing::warn!(
                    request_id = %request_id,
                    %err,
                    "failed to create standard dynamic virtual display"
                );
                let reject = AuthorizedSession::reject_add_virtual_display(
                    &request_id,
                    format!("Virtual display creation failed: {err}"),
                );
                self.send_ch1_envelope(&reject);
                return;
            }
        };

        let envelopes = {
            let Some(session) = self.authorized_session_mut() else {
                let _ = self.virtual_display_manager.close_display(&slot_display_id);
                return;
            };
            session.register_virtual_display(
                &request_id,
                managed.desc,
                managed.display_name,
                managed.output_name,
            )
        };
        self.sync_desktop_input_displays();
        self.publish_state_snapshot();
        for env in envelopes {
            self.send_ch1_envelope(&env);
        }
    }

    pub(super) fn handle_set_display_resolution_request(
        &mut self,
        req: SetDisplayResolutionRequest,
    ) {
        let virtual_target: Option<(u64, u32, u32, u32, bool)> = match self.authorized_session() {
            Some(session) => {
                let sgen = session.media_generation();
                let in_flight = session.in_flight_vdisp_resizes.contains(&req.display_id);
                session
                    .virtual_displays
                    .iter()
                    .find(|d| d.display_id == req.display_id)
                    .map(|d| (sgen, d.frame_rate, d.width, d.height, in_flight))
            }
            None => return,
        };

        if let Some((session_gen, frame_rate, cur_w, cur_h, already_in_flight)) = virtual_target {
            let Some(res) = &req.resolution else {
                let fail = Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(
                    SetDisplayResolutionResponse {
                        request_id: req.request_id,
                        result: Some(RpcResult::failed()),
                        display_id: req.display_id,
                        resolution: None,
                    },
                ));
                self.send_ch1_envelope(&fail);
                return;
            };
            if already_in_flight {
                let fail = Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(
                    SetDisplayResolutionResponse {
                        request_id: req.request_id,
                        result: Some(RpcResult::new(
                            -1,
                            "Virtual display resize already in progress",
                        )),
                        display_id: req.display_id,
                        resolution: Some(DisplayResolution {
                            width: cur_w as f32,
                            height: cur_h as f32,
                            scale: 1.0,
                        }),
                    },
                ));
                self.send_ch1_envelope(&fail);
                return;
            }
            let req_w = res.width.round().max(1.0) as u32;
            let req_h = res.height.round().max(1.0) as u32;

            if let Some(tx) = self.vdisp_op_tx.clone() {
                if let Some(session) = self.authorized_session_mut() {
                    session
                        .in_flight_vdisp_resizes
                        .insert(req.display_id.clone());
                }
                let manager = Arc::clone(&self.virtual_display_manager);
                let request_id = req.request_id;
                let display_id = req.display_id;
                tokio::task::spawn_blocking(move || {
                    let result = manager.resize_display(&display_id, req_w, req_h, frame_rate);
                    let _ = tx.blocking_send(VirtualDisplayAsyncCompleted::Resized {
                        session_gen,
                        request_id,
                        display_id,
                        prev_width: cur_w,
                        prev_height: cur_h,
                        result,
                    });
                });
                return;
            }

            let result = self.virtual_display_manager.resize_display(
                &req.display_id,
                req_w,
                req_h,
                frame_rate,
            );
            self.complete_virtual_display_resize(
                session_gen,
                req.request_id,
                req.display_id,
                cur_w,
                cur_h,
                result,
            );
            return;
        }

        let (frames, phys_resize) = {
            let Some(session) = self.authorized_session_mut() else {
                return;
            };
            session.handle_set_display_resolution(&req)
        };
        for env in frames {
            self.send_ch1_envelope(&env);
        }
        if let Some(resize) = phys_resize {
            self.apply_live_desktop_resolution_resize(
                &resize.display_id,
                resize.width,
                resize.height,
            );
            if let Some(tx) = &self.physical_stream_resize_tx {
                let _ = tx.try_send(resize);
            }
        }
        self.publish_state_snapshot();
    }

    fn complete_virtual_display_resize(
        &mut self,
        session_gen: u64,
        request_id: String,
        display_id: String,
        prev_width: u32,
        prev_height: u32,
        result: Result<ManagedVirtualDisplay, VirtualDisplayError>,
    ) {
        if let Some(session) = self.authorized_session_mut()
            && session.media_generation() == session_gen
        {
            session.in_flight_vdisp_resizes.remove(&display_id);
        }
        if self.active_authorized_session_gen() != Some(session_gen) {
            return;
        }

        match result {
            Ok(managed) => {
                let applied_w = managed.desc.width;
                let applied_h = managed.desc.height;
                let envelopes = self.authorized_session_mut().and_then(|session| {
                    session.apply_virtual_display_resolution(
                        &request_id,
                        &display_id,
                        applied_w,
                        applied_h,
                        managed.desc.position_x,
                        managed.desc.position_y,
                    )
                });
                if let Some(envelopes) = envelopes {
                    self.sync_desktop_input_displays();
                    self.apply_live_desktop_resolution_resize(&display_id, applied_w, applied_h);
                    self.publish_state_snapshot();
                    for env in envelopes {
                        self.send_ch1_envelope(&env);
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    display_id = %display_id,
                    %err,
                    "failed to resize standard virtual display"
                );
                let fail = Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(
                    SetDisplayResolutionResponse {
                        request_id,
                        result: Some(RpcResult::new(
                            -1,
                            format!("Virtual display resize failed: {err}"),
                        )),
                        display_id,
                        resolution: Some(DisplayResolution {
                            width: prev_width as f32,
                            height: prev_height as f32,
                            scale: 1.0,
                        }),
                    },
                ));
                self.send_ch1_envelope(&fail);
            }
        }
    }

    pub fn handle_virtual_display_async_completed(&mut self, done: VirtualDisplayAsyncCompleted) {
        match done {
            VirtualDisplayAsyncCompleted::Created {
                session_gen,
                request_id,
                slot_display_id,
                result,
            } => {
                self.complete_virtual_display_create(
                    session_gen,
                    request_id,
                    slot_display_id,
                    result,
                );
            }
            VirtualDisplayAsyncCompleted::Resized {
                session_gen,
                request_id,
                display_id,
                prev_width,
                prev_height,
                result,
            } => {
                self.complete_virtual_display_resize(
                    session_gen,
                    request_id,
                    display_id,
                    prev_width,
                    prev_height,
                    result,
                );
            }
        }
    }

    pub(super) fn handle_close_display_request(&mut self, req: CloseDisplayRequest) {
        if let Some(session) = self.authorized_session_mut() {
            for target_id in &req.display_id {
                if let Some(worker) = session.wireless.desktop_workers.remove(target_id) {
                    session.wireless.retire_desktop_worker(worker);
                }
            }
        }
        self.collect_retiring_workers();
        for target_id in &req.display_id {
            if let Err(err) = self.virtual_display_manager.close_display(target_id) {
                tracing::warn!(
                    display_id = %target_id,
                    %err,
                    "failed to destroy virtual display output during CloseDisplayRequest"
                );
            }
        }

        let (frames, stopped_streaming) = {
            let Some(session) = self.authorized_session_mut() else {
                return;
            };
            session.handle_close_display(&req)
        };
        self.sync_desktop_input_displays();
        if stopped_streaming {
            self.stop_all_wireless_streaming();
            if let Err(err) = self.rebind_stage2_inbound_channels(0) {
                tracing::warn!(
                    ?err,
                    "failed to rebind Stage 2 base inbound channels after closing last active display"
                );
            }
            let rtt = self.clock_sync.last_measurement().map_or(0, |m| m.rtt_us);
            self.push_link_telemetry(rtt, 0);
        } else if !req.display_id.is_empty() {
            self.handle_closed_displays_stream_cleanup(&req.display_id);
        }
        self.publish_state_snapshot();
        for env in frames {
            self.send_ch1_envelope(&env);
        }
    }

    pub(super) fn handle_start_display_streaming_request(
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

    pub(super) fn handle_change_display_streaming_param_request(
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

    pub(super) fn handle_stop_display_streaming_request(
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
        if let Err(err) = self.stage_stage2_inbound_channels(0) {
            tracing::warn!(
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

    pub(super) fn handle_launch_steamvr_request(&mut self, request_id: String) {
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.steamvr_state = SteamVrState::Ready;
        }
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
            AuthCh1Event::LaunchSteamVrResponse(LaunchSteamVrResponse {
                request_id,
                result: Some(RpcResult::success()),
            }),
        ));
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(
            UpdateSteamVrStateEvent {
                steamvr_state: SteamVrState::Ready.as_i32(),
            },
        )));
    }

    pub(super) fn handle_start_steamvr_streaming_request(&mut self, request_id: String) {
        let channels = match self.stage_stage2_inbound_channels(2) {
            Ok(ch) => ch,
            Err(err) => {
                tracing::error!(?err, "Stage 2 VR stereo channel allocation failed");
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

        self.pending_openxr_session_exit_deadline = None;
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

        self.refresh_streaming_telemetry_metadata();
        self.push_streaming_telemetry();
        self.sync_host_input_capture_config();
        self.publish_state_snapshot();
    }

    /// 优雅退出 VR 串流并通知头显切回桌面流（严格按 `S10b` 时序）。
    pub fn exit_vr_streaming_to_desktop(&mut self) -> Result<(), String> {
        let draining_worker = {
            let Some(session) = self.authorized_session_mut() else {
                return Err(
                    "not in an authorized headset session; cannot exit VR streaming".to_owned(),
                );
            };
            session.set_video_streaming_active(false);
            let draining_worker = session.wireless.vr_worker.take();
            session.wireless.last_stream_frame_at = None;
            session.wireless.udp_probe = None;
            session.wireless.hmd_vr_left_channel = None;
            session.wireless.hmd_vr_right_channel = None;
            session.tracking_ingestor.reset();
            session.wireless.steamvr_state = SteamVrState::Standby;
            session.wireless.active_mode = ActiveStreamingMode::Idle;
            session.wireless.streaming_telemetry = StreamingTelemetryView::default();
            draining_worker
        };
        self.audio_bridge.set_direct_media_streaming(None);
        self.apply_hmd_link_telemetry_to_view();
        if let Err(err) = self.stage_stage2_inbound_channels(0) {
            tracing::warn!(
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
            for env in &exit_envelopes {
                self.send_ch1_envelope(env);
            }
        }

        self.push_streaming_telemetry();
        self.sync_host_input_capture_config();
        self.publish_state_snapshot();
        Ok(())
    }

    pub(super) fn handle_set_streaming_session_param_response(
        &mut self,
        resp: SetStreamingSessionParamResponse,
    ) {
        if let Some(session) = self.authorized_session()
            && let Some(expected_id) = session.wireless.latest_session_param_req_id.as_deref()
            && expected_id != resp.request_id
        {
            tracing::info!(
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
                self.apply_hmd_link_telemetry_to_view();
                self.push_streaming_telemetry();
                self.on_desktop_streaming_stopped();
                self.publish_state_snapshot();
            }
        }
    }

    pub fn prepare_desktop_stream_capture_source(
        &mut self,
        session_gen: u64,
        display_id: &str,
        is_virtual: bool,
    ) -> Result<
        (
            DesktopCaptureConfig,
            DesktopWorkerCaptureSource,
            Option<DesktopFrameProviderFactory>,
        ),
        String,
    > {
        let mut capture_config = self.desktop_capture_config.clone();
        capture_config.paint_cursors = self.effective_desktop_paint_cursors();
        if let Some(session) = self.authorized_session_mut()
            && session.wireless.desktop_workers.is_empty()
        {
            session.cursor_style_tracker.reset();
        }
        if capture_config.cursor_observer.is_none() {
            capture_config.cursor_observer =
                self.build_desktop_cursor_observer(session_gen, display_id);
        }
        let (capture_source, factory) = if is_virtual {
            match self.virtual_display_manager.capture_handle(display_id) {
                Ok(VirtualDisplayCaptureHandle::WaylandOutput { output_name }) => {
                    capture_config.connector_name = Some(output_name);
                    capture_config.strict_connector_match = true;
                    (
                        DesktopWorkerCaptureSource::WaylandVirtualOutput(capture_config.clone()),
                        self.desktop_frame_provider_factory.clone(),
                    )
                }
                Ok(VirtualDisplayCaptureHandle::PipeWireNode { node_id, pw_fd }) => (
                    DesktopWorkerCaptureSource::PortalVirtualPipeWire {
                        node_id,
                        pw_fd,
                        cursor_observer: capture_config.cursor_observer.clone(),
                    },
                    self.desktop_frame_provider_factory.clone(),
                ),
                Err(err) => {
                    let test_virtual_output_name = if self.desktop_frame_provider_factory.is_some()
                    {
                        self.virtual_display_manager
                            .get(display_id)
                            .map(|m| m.output_name)
                            .or_else(|| {
                                self.authorized_session().and_then(|session| {
                                    session
                                        .virtual_displays
                                        .iter()
                                        .find(|v| v.display_id == display_id)
                                        .map(|v| format!("PICO-VIRTUAL-{}", v.display_id))
                                })
                            })
                    } else {
                        None
                    };
                    if let (Some(test_factory), Some(output_name)) = (
                        self.desktop_frame_provider_factory.clone(),
                        test_virtual_output_name,
                    ) {
                        capture_config.connector_name = Some(output_name);
                        capture_config.strict_connector_match = true;
                        (
                            DesktopWorkerCaptureSource::WaylandVirtualOutput(
                                capture_config.clone(),
                            ),
                            Some(test_factory),
                        )
                    } else {
                        return Err(format!(
                            "real virtual output capture handle unavailable: {err}"
                        ));
                    }
                }
            }
        } else {
            if capture_config.connector_name.is_none()
                && let Some(session) = self.authorized_session()
                && let Some(phys) = session
                    .physical_displays
                    .iter()
                    .find(|d| d.display_id == display_id)
                && !phys.connector_name.is_empty()
                && phys.connector_name != "PrimaryDisplay"
            {
                capture_config.connector_name = Some(phys.connector_name.clone());
            }
            (
                DesktopWorkerCaptureSource::Auto(capture_config.clone()),
                self.desktop_frame_provider_factory.clone(),
            )
        };
        Ok((capture_config, capture_source, factory))
    }

    fn start_or_update_desktop_workers(&mut self) {
        let Some((session_gen, tracks_empty, stale_ids)) =
            self.authorized_session_mut().map(|session| {
                session.wireless.cancel_draining_vr_workers();
                let sgen = session.media_generation();
                if session.wireless.desktop_tracks.is_empty() {
                    session.cursor_style_tracker.reset();
                    session.wireless.retire_all_desktop_workers();
                    return (sgen, true, Vec::new());
                }
                let active_ids: BTreeSet<String> = session
                    .wireless
                    .desktop_tracks
                    .iter()
                    .map(|t| t.display_id.clone())
                    .collect();
                let stale_ids: Vec<String> = session
                    .wireless
                    .desktop_workers
                    .keys()
                    .filter(|id| !active_ids.contains(*id))
                    .cloned()
                    .collect();
                for stale in &stale_ids {
                    if let Some(worker) = session.wireless.desktop_workers.remove(stale) {
                        session.wireless.retire_desktop_worker(worker);
                    }
                    session.wireless.desktop_track_pushed_frames.remove(stale);
                    session.wireless.desktop_track_live_fps.remove(stale);
                    session.wireless.desktop_track_last_frame_at.remove(stale);
                }
                (sgen, false, stale_ids)
            })
        else {
            return;
        };
        self.collect_retiring_workers();
        if tracks_empty {
            return;
        }
        for stale in stale_ids {
            self.remove_desktop_cursor_display(&stale);
        }

        self.sync_abr_settings_and_apply();
        let Some((active_abr_target_kbps, active_tracks, desktop_codec, tracks_snapshot)) =
            self.authorized_session().map(|s| {
                (
                    s.wireless.abr.target_kbps(),
                    s.wireless.desktop_tracks.len().max(1) as u32,
                    s.wireless.desktop_codec,
                    s.wireless.desktop_tracks.clone(),
                )
            })
        else {
            return;
        };

        for (track_idx, track) in tracks_snapshot.into_iter().enumerate() {
            let hmd_video_ch = track.hmd_video_channel.unwrap_or_else(|| {
                if track_idx == 0 {
                    5
                } else {
                    7u8.saturating_add((track_idx - 1) as u8)
                }
            });
            let effective_bitrate_kbps =
                self.desktop_track_scaled_bitrate_kbps(track.bitrate_kbps, active_abr_target_kbps);
            let updated_existing = self
                .authorized_session()
                .and_then(|s| s.wireless.desktop_workers.get(&track.display_id))
                .map(|worker| {
                    worker.update_outbound_channel(hmd_video_ch);
                    worker.update_active_video_tracks(active_tracks);
                    worker.reconfigure(
                        track.visible_width,
                        track.visible_height,
                        track.frame_rate,
                        effective_bitrate_kbps,
                    );
                })
                .is_some();
            if updated_existing {
                continue;
            }

            let (Some(media_tx), queue_metrics) = (
                self.active_transport
                    .as_ref()
                    .and_then(ActiveTransportHandle::clone_media_sender),
                self.active_transport
                    .as_ref()
                    .map(ActiveTransportHandle::clone_queue_metrics),
            ) else {
                break;
            };
            let gpu_ctx = match self.ensure_default_gpu_context() {
                Ok(ctx) => ctx,
                Err(err) => {
                    tracing::warn!(%err, display_id = %track.display_id, "skipping desktop wireless encoder thread (no available Vulkan GPU)");
                    break;
                }
            };
            let telemetry_tx = match &self.stream_telemetry_tx {
                Some(tx) => tx.clone(),
                None => {
                    let (tx, _rx) = mpsc::channel(1);
                    tx
                }
            };
            let (capture_config, capture_source, factory) = match self
                .prepare_desktop_stream_capture_source(
                    session_gen,
                    &track.display_id,
                    track.is_virtual,
                ) {
                Ok(plan) => plan,
                Err(reason) => {
                    tracing::warn!(
                        display_id = %track.display_id,
                        %reason,
                        "skipping virtual display stream worker"
                    );
                    continue;
                }
            };
            let params = DesktopStreamWorkerParams {
                session_gen,
                display_id: track.display_id.clone(),
                is_virtual_display: track.is_virtual,
                hmd_video_channel: hmd_video_ch,
                visible_width: track.visible_width,
                visible_height: track.visible_height,
                fps: track.frame_rate,
                bitrate_kbps: effective_bitrate_kbps,
                codec: desktop_codec,
                active_video_tracks: active_tracks,
                capture_config,
            };
            match DesktopWirelessWorker::start_with_source(
                gpu_ctx,
                params,
                capture_source,
                Arc::clone(&self.media_gate),
                media_tx,
                queue_metrics,
                telemetry_tx,
                factory,
            ) {
                Ok(worker) => {
                    if let Some(session) = self.authorized_session_mut() {
                        session
                            .wireless
                            .desktop_workers
                            .insert(track.display_id.clone(), worker);
                    }
                    tracing::info!(
                        display_id = %track.display_id,
                        is_virtual = track.is_virtual,
                        hmd_video_ch,
                        vis_w = track.visible_width,
                        vis_h = track.visible_height,
                        coded_h = track.coded_height,
                        fps = track.frame_rate,
                        "started desktop wireless GPU encoding stream thread"
                    );
                }
                Err(err) => {
                    tracing::warn!(%err, display_id = %track.display_id, "failed to start desktop wireless GPU encoding stream thread");
                }
            }
        }

        self.sync_abr_settings_and_apply();
        if let Some(target_kbps) = self
            .authorized_session()
            .map(|s| s.wireless.abr.target_kbps())
        {
            self.apply_abr_target_bitrate_online(target_kbps);
        }
        self.refresh_streaming_telemetry_metadata();
    }

    fn start_vr_stereo_worker(&mut self) {
        let Some((session_gen, left_ch, right_ch, vr_pose_rx, abr_target)) =
            self.authorized_session_mut().map(|session| {
                session.wireless.cancel_draining_vr_workers();
                if let Some(old) = session.wireless.vr_worker.take() {
                    session.wireless.retire_vr_worker(old);
                }
                (
                    session.media_generation(),
                    session.wireless.hmd_vr_left_channel.unwrap_or(5),
                    session.wireless.hmd_vr_right_channel.unwrap_or(7),
                    session.tracking_ingestor.subscribe_vr_pose(),
                    session.wireless.abr.target_kbps(),
                )
            })
        else {
            return;
        };
        self.collect_retiring_workers();

        let (Some(media_tx), queue_metrics) = (
            self.active_transport
                .as_ref()
                .and_then(ActiveTransportHandle::clone_media_sender),
            self.active_transport
                .as_ref()
                .map(ActiveTransportHandle::clone_queue_metrics),
        ) else {
            return;
        };
        let gpu_ctx = match self.ensure_default_gpu_context() {
            Ok(ctx) => ctx,
            Err(err) => {
                tracing::warn!(%err, "skipping VR stereo wireless encoder thread (no available Vulkan GPU)");
                return;
            }
        };
        let complete_tx = match &self.vr_complete_tx {
            Some(tx) => tx.clone(),
            None => {
                let (tx, _rx) = mpsc::channel(1);
                tx
            }
        };
        let telemetry_tx = match &self.stream_telemetry_tx {
            Some(tx) => tx.clone(),
            None => {
                let (tx, _rx) = mpsc::channel(1);
                tx
            }
        };
        let resolved_codec = self.vr_resolved_codec;
        let params = VrStereoWorkerParams {
            session_gen,
            left_hmd_channel: left_ch,
            right_hmd_channel: right_ch,
            encode_config: self.vr_encode_config,
            resolved_codec,
        };
        match VrStereoWirelessWorker::start(
            gpu_ctx,
            params,
            Arc::clone(&self.media_gate),
            media_tx,
            queue_metrics,
            vr_pose_rx,
            complete_tx,
            telemetry_tx,
        ) {
            Ok(worker) => {
                worker.update_total_bitrate_kbps(abr_target);
                if let Some(session) = self.authorized_session_mut() {
                    session.wireless.vr_worker = Some(worker);
                }
                tracing::info!(
                    left_ch,
                    right_ch,
                    codec = ?resolved_codec,
                    "started VR stereo dual-channel GPU encoding stream thread"
                );
            }
            Err(err) => {
                tracing::warn!(%err, "failed to start VR stereo dual-channel GPU encoding stream thread");
            }
        }
    }

    pub(super) fn apply_live_desktop_resolution_resize(
        &mut self,
        display_id: &str,
        width: u32,
        height: u32,
    ) {
        let target_w = width.max(64) & !1;
        let target_h = height.max(64) & !1;
        let updated_params = self.authorized_session_mut().and_then(|session| {
            let is_hevc = matches!(
                session.wireless.desktop_codec,
                VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit
            );
            let coded_w = if is_hevc {
                align_hevc_dim_64(target_w)
            } else {
                target_w
            };
            let coded_h = if is_hevc {
                align_hevc_dim_64(target_h)
            } else {
                target_h
            };
            session
                .wireless
                .desktop_tracks
                .iter_mut()
                .find(|t| t.display_id == display_id)
                .map(|track| {
                    track.visible_width = target_w;
                    track.visible_height = target_h;
                    track.coded_width = coded_w;
                    track.coded_height = coded_h;
                    track.bitrate_kbps =
                        compute_desktop_bitrate_kbps(target_w, target_h, track.frame_rate.max(30));
                    (track.frame_rate, track.bitrate_kbps)
                })
        });
        if let Some((fps, bitrate_kbps)) = updated_params {
            self.sync_abr_settings_and_apply();
            if let Some(worker) = self
                .authorized_session()
                .and_then(|s| s.wireless.desktop_workers.get(display_id))
            {
                worker.reconfigure(target_w, target_h, fps, bitrate_kbps);
            }
            if let Some(target_kbps) = self
                .authorized_session()
                .map(|s| s.wireless.abr.target_kbps())
            {
                self.apply_abr_target_bitrate_online(target_kbps);
            }
            self.refresh_streaming_telemetry_metadata();
            self.push_streaming_telemetry();
        }
    }

    /// 立即向对端已协商 `ControlTrack` 触发一次 `autoRatePanel` 推送（供定时与集成测试复用）。
    pub fn emit_auto_rate_panel_now(&mut self) {
        self.maybe_send_auto_rate_panel();
    }

    pub(super) fn maybe_send_auto_rate_panel(&mut self) {
        let total_bitrate_mbps = self.vr_encode_config.total_bitrate_mbps;
        let mut desktop_telemetry_updated = false;
        let vr_wire_payload = self.authorized_session_mut().and_then(|session| {
            let active = session.wireless.abr.is_active();
            let target_kbps = session.wireless.abr.target_kbps();
            let ceiling_kbps = session.wireless.abr.ceiling_kbps();
            match session.wireless.active_mode {
                ActiveStreamingMode::Idle => None,
                ActiveStreamingMode::Desktop => {
                    // 桌面模式下头显 `streaming_session_device.cpp` 不处理控制轨上的 `ChangeConfigEvent`
                    // （发送会触发 `undefined event= ChangeConfigEvent` 报错），仅按桌面 kbps 上限刷新本地遥测。
                    let qos_ratio = compute_auto_rate_panel_qos_ratio_for_kbps(
                        session.wireless.last_qos_rx_kbps,
                        ceiling_kbps,
                    );
                    let st = &mut session.wireless.streaming_telemetry;
                    st.abr_active = active;
                    st.abr_ceiling_bitrate_kbps = ceiling_kbps;
                    st.abr_qos_ratio = qos_ratio;
                    st.target_bitrate_kbps = target_kbps;
                    desktop_telemetry_updated = true;
                    None
                }
                ActiveStreamingMode::VrStereo => {
                    let ctrl_ch = session.wireless.hmd_control_channel?;
                    let qos_ratio = compute_auto_rate_panel_qos_ratio(
                        session.wireless.last_qos_rx_kbps,
                        total_bitrate_mbps,
                    );
                    let st = &mut session.wireless.streaming_telemetry;
                    st.abr_active = active;
                    st.abr_ceiling_bitrate_kbps = ceiling_kbps;
                    st.abr_qos_ratio = qos_ratio;
                    st.target_bitrate_kbps = target_kbps;
                    Some((ctrl_ch, active, qos_ratio, target_kbps))
                }
            }
        });
        if desktop_telemetry_updated {
            self.publish_state_snapshot();
            return;
        }
        let Some((ctrl_ch, active, qos_ratio, target_kbps)) = vr_wire_payload else {
            return;
        };
        self.publish_state_snapshot();
        let Some(transport) = &self.active_transport else {
            return;
        };
        let json = encode_auto_rate_panel_json(active, qos_ratio, target_kbps);
        let ev = SessionControlEvent::ChangeConfig(ChangeConfigEvent {
            config_json_string: json,
        });
        if let Ok(mux) = encode_session_control_mux_frame(ctrl_ch, &ev) {
            let _ = transport.try_send_control_raw(mux);
        }
    }

    pub(super) fn handle_peer_change_config(&mut self, raw_json: &str, is_dp_vr: bool) {
        let (patches, ignored) = match parse_peer_config_json(raw_json) {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::warn!(
                    len = raw_json.len(),
                    err = %err,
                    "ignoring invalid peer ChangeConfigEvent JSON"
                );
                tracing::trace!(raw_json, "invalid peer ChangeConfigEvent raw JSON payload");
                return;
            }
        };

        if !ignored.is_empty() {
            self.security_stats.ignored_peer_connect_fields = self
                .security_stats
                .ignored_peer_connect_fields
                .saturating_add(ignored.fields.len() as u64);
            tracing::warn!(
                fields = ?ignored.fields,
                "blocked connect.* fields in peer ChangeConfigEvent; HostConnectPolicy unchanged"
            );
        }

        if patches.is_empty() {
            return;
        }

        let target_runtime = patches.iter().rev().find_map(|p| match p {
            PeerConfigPatch::GameRuntime(rt) => Some(*rt),
            _ => None,
        });
        let prev_pref = self.config_store.openxr_preferred_runtime();
        let prev_rollback_runtime = prev_pref.unwrap_or_else(|| {
            if self.openxr_switcher.is_pico_currently_active() {
                OpenXrRuntimeChoice::OpenXr
            } else {
                OpenXrRuntimeChoice::SteamXr
            }
        });
        self.config_store.streaming.apply_peer_patches(&patches);

        if let Some(new_runtime) = target_runtime {
            let needs_runtime_switch = !self
                .openxr_switcher
                .activation_view(None, prev_pref)
                .is_choice_unchanged(new_runtime);
            if needs_runtime_switch {
                match self.openxr_switcher.switch_to(new_runtime) {
                    Ok(()) => {
                        self.openxr_runtime_last_error = None;
                        self.config_store
                            .set_openxr_preferred_runtime(Some(new_runtime));
                    }
                    Err(err) => {
                        tracing::warn!(
                            ?err,
                            ?new_runtime,
                            "host OpenXR runtime switch failed; rolled back"
                        );
                        self.openxr_runtime_last_error = Some(err.to_string());
                        if let Ok(rollback_json) =
                            PeerConfigPatch::GameRuntime(prev_rollback_runtime)
                                .encode_incremental_wire_json_for_mode(is_dp_vr)
                        {
                            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                                AuthCh1Event::ChangeConfig(ChangeConfigEvent {
                                    config_json_string: rollback_json,
                                }),
                            ));
                        }
                    }
                }
            } else {
                self.config_store
                    .set_openxr_preferred_runtime(Some(new_runtime));
            }
        }

        self.clipboard_sync
            .set_enabled(self.config_store.streaming.desktop_clipboard);
        if !self.config_store.streaming.desktop_clipboard
            && let Some(session) = self.authorized_session_mut()
        {
            session.pending_remote_clipboard_writes.clear();
        }
        self.sync_vr_encode_config_from_streaming();
        self.sync_abr_settings_and_apply();
        self.audio_bridge.update_policy_with_volume(
            self.config_store.streaming.audio_output,
            self.config_store.streaming.audio_mic_enabled,
            self.config_store.streaming.audio_mic_volume_pct,
        );
        let _ = self.config_store.save_atomic();
        self.publish_state_snapshot();
    }

    /// 彻底停止当前会话内桌面/VR 编码推流线程（非阻塞下放 join）、`"PUPB"` UDP 探针并归零无线推流与追踪状态。
    pub fn stop_all_wireless_streaming(&mut self) {
        self.stop_all_wireless_streaming_inner(true);
    }

    pub(super) fn stop_all_wireless_streaming_inner(&mut self, sync_host_input_capture: bool) {
        self.desktop_input.release_all_pressed();
        self.host_cursor_position.clear();
        if let Some(session) = self.authorized_session_mut() {
            session.cursor_style_tracker.reset();
            session.wireless.cancel_draining_vr_workers();
            session.wireless.retire_all_desktop_workers();
            if let Some(worker) = session.wireless.vr_worker.take() {
                session.wireless.retire_vr_worker(worker);
            }
            session.wireless.last_stream_frame_at = None;
            session.wireless.udp_probe = None;
            session.tracking_ingestor.reset();
            session.wireless.desktop_tracks.clear();
            session.wireless.hmd_audio_downlink_channel = None;
            session.wireless.hmd_control_channel = None;
            session.wireless.hmd_vr_left_channel = None;
            session.wireless.hmd_vr_right_channel = None;
            session.wireless.active_mode = ActiveStreamingMode::Idle;
            session.wireless.steamvr_state = SteamVrState::Standby;
            session.wireless.last_qos_rx_kbps = 0;
            session.wireless.last_hmd_desktop_fps = 0;
            session.wireless.abr_last_dropped_frames = 0;
            session.wireless.abr_last_window_loss_ratio = 0.0;
            session.wireless.last_tracking_push_at = None;
            session.wireless.streaming_telemetry = StreamingTelemetryView::default();
        }
        self.collect_retiring_workers();
        self.audio_bridge.set_direct_media_streaming(None);
        self.apply_hmd_link_telemetry_to_view();
        self.push_streaming_telemetry();
        if sync_host_input_capture {
            self.on_desktop_streaming_stopped();
        }
    }

    pub(super) fn on_desktop_streaming_stopped(&mut self) {
        self.host_cursor_position.clear();
        let keep_pure_km = matches!(
            &self.connection,
            ConnectionSlot::Authorized { session, .. } if session.km_reverse_control_only
        );
        if !keep_pure_km && self.is_pch_control_engaged() {
            self.exit_pch_to_local_desktop(false, HostCaptureDeactivateReason::ModeDisabled, true);
        } else {
            self.sync_host_input_capture_config();
        }
    }
}
