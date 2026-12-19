use std::net::IpAddr;
use std::sync::Arc;

use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{
    ConnectionType, DEFAULT_SESSION_NAME, DEFAULT_STREAM_FRAMING_MODE, DEFAULT_UDP_PROBE_MODE,
    DisplayResolution, DisplayStreamingParam, RpcResult, SessionActionType, SessionParam,
    SetStreamingSessionParamRequest, StreamFramingParam, TrackDirection, TransportParam,
    UdpProbeParam, VideoCodecParam, VideoTrack,
};
use tokio::sync::mpsc;

use crate::channel_table::{ChannelBindError, DEFAULT_PDC_RESERVED_CHANNEL, MediaChannelRole};
use crate::daemon_core::DaemonCore;
use crate::daemon_core::session_state::{
    NegotiatedDesktopTrack, Stage2LocalChannels, generate_short_wire_id,
};
use crate::gpu_vulkan::VulkanGpuContext;
use crate::udp_probe::{UdpProbeHandle, UdpProbeMode, generate_probe_session_id};
use crate::wireless_stream::codec_profile_to_wire_kind;

impl DaemonCore {
    pub(in crate::daemon_core) fn ensure_default_gpu_context(
        &mut self,
    ) -> Result<Arc<VulkanGpuContext>, String> {
        if let Some(existing) = self.vulkan_contexts.values().next() {
            return Ok(Arc::clone(existing));
        }
        let created = VulkanGpuContext::new_default()
            .map_err(|err| format!("failed to initialize default Vulkan GPU context: {err}"))?;
        self.vulkan_contexts
            .insert(created.device_uuid(), Arc::clone(&created));
        Ok(created)
    }

    pub(in crate::daemon_core) fn peer_ip_addr(&self) -> IpAddr {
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

    pub(in crate::daemon_core) fn rebind_stage2_inbound_channels(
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
    pub(in crate::daemon_core) fn stage_stage2_inbound_channels(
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

    pub(in crate::daemon_core) fn commit_pending_inbound_channel_table(&mut self) {
        if let Some(target_table) = self
            .authorized_session_mut()
            .and_then(|s| s.wireless.pending_inbound_channel_table.take())
        {
            self.channel_table = target_table;
        }
    }

    pub(in crate::daemon_core) fn sync_desktop_track_feedback_channels(
        &mut self,
    ) -> Result<(), ChannelBindError> {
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

    pub(in crate::daemon_core) fn handle_closed_displays_stream_cleanup(
        &mut self,
        closed_ids: &[String],
    ) {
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
                    target: super::LOG_TARGET,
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
                target: super::LOG_TARGET,
                ?err,
                "failed to rebind remaining desktop feedback channels after closing virtual display"
            );
        }
        let udp_probe = self.current_udp_probe_param();
        let video_tracks = self.build_desktop_video_tracks();
        let Some((session_id, audio_tracks, control_track)) = self.authorized_session().map(|s| {
            (
                s.wireless.session_id.clone(),
                s.wireless.base_audio_tracks(),
                s.wireless.base_control_track(),
            )
        }) else {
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

    pub(super) fn bind_fresh_udp_probe(&mut self, mode: UdpProbeMode) -> Option<UdpProbeParam> {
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
                tracing::warn!(
                    target: super::LOG_TARGET,
                    ?err,
                    "failed to bind PUPB unicast UDP probe port"
                );
                session.wireless.udp_probe = None;
                None
            }
        }
    }

    pub(super) fn current_udp_probe_param(&self) -> Option<UdpProbeParam> {
        self.authorized_session()
            .and_then(|s| s.wireless.udp_probe.as_ref())
            .map(|p| UdpProbeParam {
                port: u32::from(p.local_port()),
                probe_session_id: p.probe_session_id(),
                mode_or_version: DEFAULT_UDP_PROBE_MODE,
            })
    }

    pub(super) fn sanitize_desktop_response_params(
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

    pub(super) fn build_desktop_video_tracks(&self) -> Vec<VideoTrack> {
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
}
